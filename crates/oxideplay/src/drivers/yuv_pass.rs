//! The YUV → RGB render pass of the winit driver, independent of any
//! window: plane textures, colour uniform, orientation and letterbox.
//!
//! [`YuvPass::upload`] hands the planes of a decoded picture to the GPU
//! straight from the frame's own buffers, at their own stride — one
//! `R8Unorm` texture per plane, or `R16Unorm` for the 10 / 12 / 16-bit
//! formats when the adapter can sample it. Only the layouts with no
//! planar YUV texture equivalent (RGB, palettes, semi-planar, …) and
//! pictures larger than the adapter's texture limit take the software
//! conversion to 8-bit 4:2:0.
//!
//! A picture that is in GPU textures already — the two planes of a
//! hardware decoder's buffer, see [`Biplanar`] — is drawn from them by
//! [`YuvPass::show_biplanar`], through the same colour matrix, tone map
//! and placement.
//!
//! The textures keep the last picture, so [`YuvPass::draw`] can repeat
//! it — while paused, or after a resize — without a new upload.

use oxideav_core::{
    ColorRange, ColorSignal, MatrixCoefficients, PixelFormat, VideoFrame, VideoGeometry, VideoPlane,
};

use crate::drivers::placement::Placement;
use crate::drivers::tone_map::{Curve, ToneMap};
use crate::drivers::video_convert::to_yuv420p;
use crate::drivers::yuv_color::{SampleDepth, resolve, yuv_to_rgb_rows};

/// Stream-level shape of the pictures (off `CodecParameters`).
#[derive(Clone, Copy, Debug)]
pub struct SourceShape {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub signal: ColorSignal,
    pub geometry: VideoGeometry,
}

/// Texture format and size of the three planes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlaneLayout {
    texel: wgpu::TextureFormat,
    dims: [(u32, u32); 3],
}

struct PlaneSet {
    layout: PlaneLayout,
    textures: [wgpu::Texture; 3],
    bind_group: wgpu::BindGroup,
}

/// A picture that is in two GPU textures already: luma, and chroma as
/// interleaved (Cb, Cr) pairs in the red and green channels — the
/// layout hardware decoders write. (Only macOS has a decoder whose
/// buffers are bound this way so far; the drawing is the same anywhere.)
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct Biplanar {
    /// `R8Unorm` or `R16Unorm`, the size of the picture.
    pub luma: wgpu::Texture,
    /// `Rg8Unorm` or `Rg16Unorm`, the size of the chroma grid.
    pub chroma: wgpu::Texture,
    /// Significant bits per sample. Above 8 they are the **top** bits of
    /// the 16-bit texels, as in the `P010` family.
    pub bits: u32,
    /// Whatever the textures borrow their storage from (a decoder
    /// buffer). Dropped once the GPU has finished every draw of this
    /// picture.
    pub pin: Option<Box<dyn Send>>,
}

/// The picture [`YuvPass::draw`] repeats. (One value per pass: nothing
/// is gained by boxing the larger variant, the one every upload from
/// memory goes through.)
#[allow(clippy::large_enum_variant)]
enum Planes {
    /// Uploaded from memory.
    Planar(PlaneSet),
    /// Drawn from textures handed in.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Biplanar {
        bind_group: wgpu::BindGroup,
        pin: Option<Box<dyn Send>>,
    },
}

/// Floats in the uniform block (eleven `vec4<f32>`).
const UNIFORM_FLOATS: usize = 44;

pub struct YuvPass {
    /// Draws SDR BT.709 pictures.
    plain: wgpu::RenderPipeline,
    /// Draws everything that needs its [`ToneMap`].
    tone_mapped: wgpu::RenderPipeline,
    /// The same two for [`Biplanar`] pictures, built when the first one
    /// arrives.
    biplanar: Option<[wgpu::RenderPipeline; 2]>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    shader: wgpu::ShaderModule,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pipeline_layout: wgpu::PipelineLayout,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    target_format: wgpu::TextureFormat,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform_buffer: wgpu::Buffer,
    /// Adapter limit on a texture side.
    max_texture_dim: u32,
    /// `R16Unorm` can be created and linearly filtered.
    deep_textures: bool,
    planes: Option<Planes>,
    /// Where the picture in `planes` goes in the target.
    placement: Placement,
    /// Shown part of that picture (left, top, width, height), as shares
    /// of it.
    crop: [f32; 4],
    chroma_scale: [f32; 2],
    rows: [[f32; 4]; 3],
    /// From the stream's R'G'B' to the display's.
    tone_map: ToneMap,
    /// One-shot guard of the "downscaling content" notice.
    warned_downscale: bool,
}

/// The features to request so deep formats can be uploaded as they are.
pub fn wanted_features(adapter: &wgpu::Adapter) -> wgpu::Features {
    adapter.features() & wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
}

/// Whether a device created with [`wanted_features`] can sample
/// `R16Unorm` with linear filtering.
pub fn samples_deep_textures(adapter: &wgpu::Adapter) -> bool {
    adapter
        .features()
        .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
        && adapter
            .get_texture_format_features(wgpu::TextureFormat::R16Unorm)
            .flags
            .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE)
}

impl YuvPass {
    pub fn new(
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
        max_texture_dim: u32,
        deep_textures: bool,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv_to_rgb"),
            source: wgpu::ShaderSource::Wgsl(include_str!("yuv_to_rgb.wgsl").into()),
        });

        let plane_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv-bgl"),
            entries: &[
                plane_entry(0),
                plane_entry(1),
                plane_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv-pl"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let pipeline = |entry_point| {
            pipeline(
                device,
                &pipeline_layout,
                &shader,
                target_format,
                entry_point,
            )
        };

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("yuv-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("yuv-uniform"),
            size: (UNIFORM_FLOATS * size_of::<f32>()) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Self {
            plain: pipeline("fs"),
            tone_mapped: pipeline("fs_tone_mapped"),
            biplanar: None,
            shader,
            pipeline_layout,
            target_format,
            bind_group_layout,
            sampler,
            uniform_buffer,
            max_texture_dim,
            deep_textures,
            planes: None,
            placement: Placement::new(1, 1, &VideoGeometry::new()),
            crop: [0.0; 4],
            chroma_scale: [1.0; 2],
            rows: [[0.0; 4]; 3],
            tone_map: ToneMap::new(ColorSignal::unspecified()),
            warned_downscale: false,
        }
    }

    /// Whether 16-bit normalised textures can be sampled.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn deep_textures(&self) -> bool {
        self.deep_textures
    }

    /// Upload `frame`. An empty shape leaves the previous picture up.
    pub fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &VideoFrame,
        shape: SourceShape,
    ) {
        let (w, h) = (shape.width, shape.height);
        if w == 0 || h == 0 {
            return;
        }
        // A per-picture record overrides the stream's signal.
        let signal = frame.color_signal().unwrap_or_default().or(shape.signal);
        let (mut range, mut matrix) = resolve(signal, shape.format, w, h);

        if let Some((layout, depth)) = self.direct_layout(frame, shape) {
            self.ensure_planes(device, queue, layout);
            self.write_planes(queue, layout, &frame.planes);
            self.rows = yuv_to_rgb_rows(range, matrix, depth);
            self.chroma_scale = chroma_scale(shape.format, w, h);
        } else {
            let converted = convert_planes(
                frame,
                shape,
                self.max_texture_dim,
                &mut self.warned_downscale,
            );
            let Some((planes, pw, ph)) = converted else {
                return;
            };
            // `Yuv420P` out of pixfmt: limited range, and BT.601 when
            // the source was not YUV to begin with. A YUV source keeps
            // its matrix, and its range too unless the label is one of
            // the `YuvJ*` the conversion compresses.
            if shape.format.chroma_subsampling().is_none() {
                (range, matrix) = (ColorRange::Limited, MatrixCoefficients::BT601_525);
            } else if shape.format.implied_color_range() == Some(ColorRange::Full) {
                range = ColorRange::Limited;
            }
            let layout = PlaneLayout {
                texel: wgpu::TextureFormat::R8Unorm,
                dims: plane_dims(PixelFormat::Yuv420P, pw, ph),
            };
            self.ensure_planes(device, queue, layout);
            self.write_planes(queue, layout, &planes);
            self.rows = yuv_to_rgb_rows(range, matrix, SampleDepth::EIGHT);
            self.chroma_scale = chroma_scale(PixelFormat::Yuv420P, pw, ph);
        }
        self.place(signal, shape);
    }

    /// Show a picture that is in textures already. An empty shape leaves
    /// the previous picture up.
    ///
    /// Range, matrix, tone map, crop and orientation are the stream's,
    /// resolved exactly as [`upload`](Self::upload) resolves them for a
    /// frame without a colour record of its own.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn show_biplanar(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        picture: Biplanar,
        shape: SourceShape,
    ) {
        let (w, h) = (shape.width, shape.height);
        if w == 0 || h == 0 {
            return;
        }
        let (range, matrix) = resolve(shape.signal, shape.format, w, h);
        let deep = picture.bits > 8;
        let depth = SampleDepth {
            bits: picture.bits,
            texel_bits: if deep { 16 } else { 8 },
        };
        let mut rows = yuv_to_rgb_rows(range, matrix, depth);
        if deep {
            // The matrix expects the samples in the low bits of the
            // texel; these are in the high ones.
            let low = 1.0 / (1u32 << (16 - picture.bits)) as f32;
            for row in &mut rows {
                for weight in &mut row[..3] {
                    *weight *= low;
                }
            }
        }
        if self.biplanar.is_none() {
            let pipeline = |entry_point| {
                pipeline(
                    device,
                    &self.pipeline_layout,
                    &self.shader,
                    self.target_format,
                    entry_point,
                )
            };
            self.biplanar = Some([pipeline("fs_biplanar"), pipeline("fs_biplanar_tone_mapped")]);
        }
        let luma = picture.luma.create_view(&Default::default());
        let chroma = picture.chroma.create_view(&Default::default());
        // The third plane's slot has to hold something.
        let bind_group = self.bind_group(device, [&luma, &chroma, &chroma]);
        self.replace_planes(
            queue,
            Planes::Biplanar {
                bind_group,
                pin: picture.pin,
            },
        );
        self.rows = rows;
        self.chroma_scale = chroma_scale(shape.format, w, h);
        self.place(shape.signal, shape);
    }

    /// Tone map and placement of the picture just taken.
    fn place(&mut self, signal: ColorSignal, shape: SourceShape) {
        let (w, h) = (shape.width, shape.height);
        self.tone_map = ToneMap::new(signal);
        self.placement = Placement::new(w, h, &shape.geometry);
        let [left, top, width, height] = self.placement.crop;
        let (w, h) = (f64::from(w), f64::from(h));
        self.crop = [left / w, top / h, width / w, height / h].map(|v| v as f32);
    }

    /// Put `planes` in place of the picture shown so far.
    ///
    /// A decoder buffer the old picture borrowed is given back only once
    /// the GPU has finished everything submitted so far, which includes
    /// the last draw of that picture: the decoder is free to write into
    /// the buffer from that moment on.
    fn replace_planes(&mut self, queue: &wgpu::Queue, planes: Planes) {
        if let Some(Planes::Biplanar { pin: Some(pin), .. }) = self.planes.replace(planes) {
            queue.on_submitted_work_done(move || drop(pin));
        }
    }

    /// Fit the upright picture into a `width × height` target (letterbox
    /// / pillarbox) and write the uniform block. Call once per submit,
    /// before [`draw`](Self::draw).
    pub fn prepare(&self, queue: &wgpu::Queue, width: u32, height: u32) {
        let [to_u, to_v] = self
            .placement
            .fit(width, height)
            .map(|[x, y, offset]| [x as f32, y as f32, offset as f32, 0.0]);
        let [cx, cy] = self.chroma_scale;
        let [to_r, to_g, to_b] = self.rows;
        let map = &self.tone_map;
        let [gamut_r, gamut_g, gamut_b] = map
            .gamut
            .map(|[r, g, b]| [r as f32, g as f32, b as f32, 0.0]);
        let tone = [map.curve as u8 as f64, map.knee, map.pq_peak, map.pq_white];
        let u: [[f32; 4]; UNIFORM_FLOATS / 4] = [
            to_u,
            to_v,
            self.crop,
            [cx, cy, 0.0, 0.0],
            to_r,
            to_g,
            to_b,
            gamut_r,
            gamut_g,
            gamut_b,
            tone.map(|v| v as f32),
        ];
        queue.write_buffer(&self.uniform_buffer, 0, bytemuck::cast_slice(&u));
    }

    /// Draw the retained picture over `view`; plain black before the
    /// first upload.
    pub fn draw(&self, encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("yuv-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let tone_mapped = self.tone_map.curve != Curve::AsIs;
        let (pipeline, bind_group) = match self.planes.as_ref() {
            Some(Planes::Planar(set)) if tone_mapped => (&self.tone_mapped, &set.bind_group),
            Some(Planes::Planar(set)) => (&self.plain, &set.bind_group),
            Some(Planes::Biplanar { bind_group, .. }) => match self.biplanar.as_ref() {
                Some(pipelines) => (&pipelines[usize::from(tone_mapped)], bind_group),
                None => return,
            },
            None => return,
        };
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..3, 0..1);
    }

    /// The textures that take `frame`'s planes unconverted, or `None`
    /// when it needs the software path.
    fn direct_layout(
        &self,
        frame: &VideoFrame,
        shape: SourceShape,
    ) -> Option<(PlaneLayout, SampleDepth)> {
        let depth = planar_depth(shape.format)?;
        let texel = match depth.texel_bits {
            8 => wgpu::TextureFormat::R8Unorm,
            _ if self.deep_textures => wgpu::TextureFormat::R16Unorm,
            _ => return None,
        };
        // Mixed per-plane depths are normalised by pixfmt.
        if frame.image_plane_count() < 3 || frame.significant_bits().is_some() {
            return None;
        }
        let dims = plane_dims(shape.format, shape.width, shape.height);
        for (plane, (pw, ph)) in frame.planes.iter().zip(dims) {
            let row = pw as usize * (depth.texel_bits / 8) as usize;
            let needed = plane
                .stride
                .checked_mul(ph as usize - 1)
                .and_then(|n| n.checked_add(row))?;
            if pw.max(ph) > self.max_texture_dim
                || plane.stride < row
                || !plane.stride.is_multiple_of(row / pw as usize)
                || u32::try_from(plane.stride).is_err()
                || plane.data.len() < needed
            {
                return None;
            }
        }
        Some((PlaneLayout { texel, dims }, depth))
    }

    /// (Re)create the plane textures when their format or size changes.
    fn ensure_planes(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, layout: PlaneLayout) {
        if matches!(&self.planes, Some(Planes::Planar(p)) if p.layout == layout) {
            return;
        }
        let textures = layout.dims.map(|(width, height)| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("yuv-plane"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: layout.texel,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        });
        let views = textures
            .each_ref()
            .map(|t| t.create_view(&wgpu::TextureViewDescriptor::default()));
        let bind_group = self.bind_group(device, views.each_ref());
        self.replace_planes(
            queue,
            Planes::Planar(PlaneSet {
                layout,
                textures,
                bind_group,
            }),
        );
    }

    /// The three plane slots, the sampler and the uniform block.
    fn bind_group(&self, device: &wgpu::Device, views: [&wgpu::TextureView; 3]) -> wgpu::BindGroup {
        let view_entry = |binding: usize| wgpu::BindGroupEntry {
            binding: binding as u32,
            resource: wgpu::BindingResource::TextureView(views[binding]),
        };
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv-bg"),
            layout: &self.bind_group_layout,
            entries: &[
                view_entry(0),
                view_entry(1),
                view_entry(2),
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: self.uniform_buffer.as_entire_binding(),
                },
            ],
        })
    }

    fn write_planes(&self, queue: &wgpu::Queue, layout: PlaneLayout, planes: &[VideoPlane]) {
        let Some(Planes::Planar(set)) = self.planes.as_ref() else {
            return;
        };
        for ((texture, plane), (width, height)) in set.textures.iter().zip(planes).zip(layout.dims)
        {
            queue.write_texture(
                texture.as_image_copy(),
                &plane.data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(plane.stride as u32),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

fn pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    target_format: wgpu::TextureFormat,
    entry_point: &str,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("yuv-pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(entry_point),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: target_format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Sample depth of the three-plane YUV formats the shader reads as they
/// are; `None` for everything else.
fn planar_depth(format: PixelFormat) -> Option<SampleDepth> {
    use PixelFormat as P;
    let (bits, texel_bits) = match format {
        P::Yuv420P
        | P::Yuv422P
        | P::Yuv444P
        | P::Yuv411P
        | P::Yuv440P
        | P::YuvJ420P
        | P::YuvJ422P
        | P::YuvJ444P => (8, 8),
        P::Yuv420P10Le | P::Yuv422P10Le | P::Yuv444P10Le | P::Yuv440P10Le => (10, 16),
        P::Yuv420P12Le | P::Yuv422P12Le | P::Yuv444P12Le | P::Yuv440P12Le => (12, 16),
        P::Yuv420P16Le | P::Yuv422P16Le | P::Yuv444P16Le | P::Yuv440P16Le => (16, 16),
        _ => return None,
    };
    Some(SampleDepth { bits, texel_bits })
}

fn plane_dims(format: PixelFormat, width: u32, height: u32) -> [(u32, u32); 3] {
    [0, 1, 2].map(|i| {
        format
            .plane_dimensions(i, width, height)
            .unwrap_or((width, height))
    })
}

/// Share of the chroma planes the picture covers (an odd luma size
/// rounds the chroma grid up).
fn chroma_scale(format: PixelFormat, width: u32, height: u32) -> [f32; 2] {
    let (sx, sy) = format.chroma_subsampling().unwrap_or((0, 0));
    let share = |luma: u32, shift: u32| {
        luma as f32 / (u64::from(luma.div_ceil(1 << shift)) << shift) as f32
    };
    [share(width, sx), share(height, sy)]
}

/// Software path: 8-bit 4:2:0 planes no larger than `max_dim` a side.
/// A picture over the limit is box-filtered by the smallest integer
/// factor that fits, so the whole content stays visible. `None` when
/// nothing would be left of it.
fn convert_planes(
    frame: &VideoFrame,
    shape: SourceShape,
    max_dim: u32,
    warned: &mut bool,
) -> Option<([VideoPlane; 3], u32, u32)> {
    let (w, h) = (shape.width, shape.height);
    let yuv = to_yuv420p(frame, shape.format, w, h).ok()?;
    let plane = |data: Vec<u8>, (pw, _): (u32, u32)| VideoPlane {
        stride: pw as usize,
        data,
    };
    let longest = w.max(h);
    if longest <= max_dim {
        let mut planes = yuv.into_owned().planes.into_iter();
        return Some(([planes.next()?, planes.next()?, planes.next()?], w, h));
    }
    let scale = longest.div_ceil(max_dim).max(2);
    // Even, so both chroma axes halve exactly.
    let (new_w, new_h) = ((w / scale) & !1, (h / scale) & !1);
    if new_w == 0 || new_h == 0 {
        return None;
    }
    if !*warned {
        eprintln!(
            "oxideplay: source {w}×{h} exceeds GPU max texture dim {max_dim}; \
             downscaling to {new_w}×{new_h}"
        );
        *warned = true;
    }
    let out = plane_dims(PixelFormat::Yuv420P, new_w, new_h);
    let planes = std::array::from_fn(|i| {
        let src = &yuv.planes[i];
        plane(
            box_downsample(&src.data, src.stride, out[i], scale as usize),
            out[i],
        )
    });
    Some((planes, new_w, new_h))
}

/// Integer-factor box filter: each output byte averages one
/// `factor × factor` block of the input plane at its original stride.
fn box_downsample(src: &[u8], src_w: usize, (w, h): (u32, u32), factor: usize) -> Vec<u8> {
    let area = (factor * factor) as u32;
    let mut out = Vec::with_capacity(w as usize * h as usize);
    for oy in 0..h as usize {
        for ox in 0..w as usize {
            let sum: u32 = (0..factor)
                .map(|dy| {
                    let at = (oy * factor + dy) * src_w + ox * factor;
                    src[at..at + factor]
                        .iter()
                        .map(|&s| u32::from(s))
                        .sum::<u32>()
                })
                .sum();
            out.push((sum / area) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::tone_map::reference;
    use oxideav_core::{CleanAperture, DisplayMatrix, DisplayOrientation, Rational};

    struct Gpu {
        device: wgpu::Device,
        queue: wgpu::Queue,
        max_dim: u32,
        deep: bool,
    }

    fn gpu() -> Option<Gpu> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            flags: wgpu::InstanceFlags::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options: wgpu::BackendOptions::default(),
            display: None,
        });
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .ok()?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_features: wanted_features(&adapter),
            ..Default::default()
        }))
        .ok()?;
        Some(Gpu {
            max_dim: device.limits().max_texture_dimension_2d,
            deep: samples_deep_textures(&adapter),
            device,
            queue,
        })
    }

    /// Draw the pass into a `w × h` RGBA target and read it back.
    fn draw(gpu: &Gpu, pass: &YuvPass, w: u32, h: u32) -> Vec<[u8; 4]> {
        let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let row = (w * 4).next_multiple_of(256);
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(row * h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        pass.prepare(&gpu.queue, w, h);
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        pass.draw(&mut encoder, &target.create_view(&Default::default()));
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: None,
                },
            },
            target.size(),
        );
        gpu.queue.submit(Some(encoder.finish()));
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |r| r.expect("map"));
        gpu.device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll");
        let data = slice.get_mapped_range();
        data.chunks(row as usize)
            .flat_map(|r| r[..w as usize * 4].as_chunks::<4>().0.to_vec())
            .collect()
    }

    /// A one-colour frame of `format`, every row padded by `pad` bytes
    /// of `0xEE` that must never reach the screen.
    fn flat(format: PixelFormat, w: u32, h: u32, codes: [u16; 3], pad: usize) -> VideoFrame {
        let deep = planar_depth(format).expect("planar").texel_bits == 16;
        let planes = plane_dims(format, w, h)
            .into_iter()
            .zip(codes)
            .map(|((pw, ph), code)| {
                let mut row: Vec<u8> = if deep {
                    code.to_le_bytes().repeat(pw as usize)
                } else {
                    vec![code as u8; pw as usize]
                };
                row.extend(std::iter::repeat_n(0xEE, pad));
                VideoPlane {
                    stride: row.len(),
                    data: row.repeat(ph as usize),
                }
            })
            .collect();
        VideoFrame { pts: None, planes }
    }

    fn shape(format: PixelFormat, width: u32, height: u32, signal: ColorSignal) -> SourceShape {
        SourceShape {
            format,
            width,
            height,
            signal,
            geometry: VideoGeometry::new(),
        }
    }

    #[test]
    fn downsampling_keeps_padding_out_of_the_picture() {
        let fmt = PixelFormat::Yuv420P;
        let frame = flat(fmt, 17, 13, [88, 100, 190], 7);
        let input = shape(fmt, 17, 13, ColorSignal::unspecified());
        let mut warned = false;
        let (planes, w, h) = convert_planes(&frame, input, 9, &mut warned).unwrap();
        assert!(warned);
        assert_eq!((w, h), (8, 6));
        for (plane, (value, n)) in planes.iter().zip([(88, 48), (100, 12), (190, 12)]) {
            assert_eq!(plane.data, vec![value; n]);
        }
    }

    fn assert_flat(px: &[[u8; 4]], want: [u8; 3], what: &str) {
        for p in px {
            for (g, w) in p.iter().zip(want) {
                assert!(g.abs_diff(w) <= 2, "{what}: {p:?} != {want:?}");
            }
        }
    }

    /// Every planar format, padded strides and odd sizes included,
    /// shows a limited-range red as red — up to the last row and column.
    #[test]
    fn every_planar_format_draws_true_colours() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        use PixelFormat as P;
        let bt709 = ColorSignal::from_code_points(1, 1, 1, false);
        for (format, shift) in [
            (P::Yuv420P, 0),
            (P::Yuv422P, 0),
            (P::Yuv444P, 0),
            (P::Yuv411P, 0),
            (P::Yuv440P, 0),
            (P::Yuv420P10Le, 2),
            (P::Yuv422P10Le, 2),
            (P::Yuv444P10Le, 2),
            (P::Yuv420P12Le, 4),
            (P::Yuv422P16Le, 8),
        ] {
            for (w, h) in [(64, 48), (33, 17)] {
                let mut pass = YuvPass::new(
                    &gpu.device,
                    wgpu::TextureFormat::Rgba8Unorm,
                    gpu.max_dim,
                    gpu.deep,
                );
                for (codes, want) in [
                    ([63, 102, 240], [255, 0, 0]),
                    ([16, 128, 128], [0, 0, 0]),
                    ([235, 128, 128], [255, 255, 255]),
                ] {
                    let frame = flat(format, w, h, codes.map(|c| c << shift), 6);
                    let s = shape(format, w, h, bt709);
                    if gpu.deep {
                        assert!(pass.direct_layout(&frame, s).is_some(), "{format:?}");
                    }
                    pass.upload(&gpu.device, &gpu.queue, &frame, s);
                    let what = format!("{format:?} {w}x{h} {codes:?}");
                    assert_flat(&draw(&gpu, &pass, w, h), want, &what);
                }
            }
        }
    }

    /// The range comes from the stream signal, then the per-frame
    /// record, then the label.
    #[test]
    fn full_range_is_honoured_wherever_it_is_stated() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        let full = ColorSignal::from_code_points(2, 2, 2, true);
        let open = ColorSignal::unspecified();
        let grey = [64, 128, 128];
        let plain = flat(PixelFormat::Yuv420P, 16, 16, grey, 0);
        let mut pass = YuvPass::new(
            &gpu.device,
            wgpu::TextureFormat::Rgba8Unorm,
            gpu.max_dim,
            gpu.deep,
        );
        for (what, frame, format, signal, want) in [
            ("stream", plain.clone(), PixelFormat::Yuv420P, full, 64),
            (
                "frame record",
                plain.clone().with_color_signal(full),
                PixelFormat::Yuv420P,
                open,
                64,
            ),
            ("label", plain.clone(), PixelFormat::YuvJ420P, open, 64),
            ("nothing", plain, PixelFormat::Yuv420P, open, 56),
        ] {
            pass.upload(
                &gpu.device,
                &gpu.queue,
                &frame,
                shape(format, 16, 16, signal),
            );
            assert_flat(&draw(&gpu, &pass, 16, 16), [want; 3], what);
        }
    }

    /// Layouts without a planar texture go through pixfmt and still
    /// come out right, as do pictures over the texture limit.
    #[test]
    fn converted_sources_draw_true_colours() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        let packed = |px: &[u8]| VideoFrame {
            pts: None,
            planes: vec![VideoPlane {
                stride: 32 * px.len(),
                data: px.repeat(32 * 32),
            }],
        };
        let new_pass = |max_dim| {
            YuvPass::new(
                &gpu.device,
                wgpu::TextureFormat::Rgba8Unorm,
                max_dim,
                gpu.deep,
            )
        };
        let open = ColorSignal::unspecified();
        let mut pass = new_pass(gpu.max_dim);
        for (px, want) in [
            ([255, 0, 0], [255, 0, 0]),
            ([255, 255, 255], [255, 255, 255]),
            ([0, 0, 0], [0, 0, 0]),
        ] {
            let s = shape(PixelFormat::Rgb24, 32, 32, open);
            pass.upload(&gpu.device, &gpu.queue, &packed(&px), s);
            assert_flat(&draw(&gpu, &pass, 32, 32), want, "rgb24");
        }

        // 4:2:0 at 101×75 against a 32-texel limit: factor 4 → 24×18.
        let mut small = new_pass(32);
        let bt709 = ColorSignal::from_code_points(1, 1, 1, false);
        let frame = flat(PixelFormat::Yuv420P, 101, 75, [63, 102, 240], 3);
        let s = shape(PixelFormat::Yuv420P, 101, 75, bt709);
        small.upload(&gpu.device, &gpu.queue, &frame, s);
        assert_flat(&draw(&gpu, &small, 101, 75), [255, 0, 0], "downscaled");
        assert!(small.warned_downscale);
    }

    /// The paused player redraws without a new upload: the picture must
    /// still be there, re-fitted to the new window shape.
    #[test]
    fn a_redraw_repeats_the_last_picture() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        let mut pass = YuvPass::new(
            &gpu.device,
            wgpu::TextureFormat::Rgba8Unorm,
            gpu.max_dim,
            gpu.deep,
        );
        assert_flat(&draw(&gpu, &pass, 8, 8), [0; 3], "before the first picture");
        let white = flat(PixelFormat::Yuv420P, 16, 16, [235, 128, 128], 0);
        let s = shape(PixelFormat::Yuv420P, 16, 16, ColorSignal::unspecified());
        pass.upload(&gpu.device, &gpu.queue, &white, s);
        assert_flat(&draw(&gpu, &pass, 16, 16), [255; 3], "first draw");
        // Twice as wide: the square picture sits between two bars.
        let wide = draw(&gpu, &pass, 32, 16);
        for row in wide.chunks(32) {
            assert_flat(&row[..8], [0; 3], "left bar");
            assert_flat(&row[8..24], [255; 3], "picture");
            assert_flat(&row[24..], [0; 3], "right bar");
        }
    }

    /// One colour per quadrant: red, green over blue, white. Every
    /// orientation, drawn at its own size, puts each where the display
    /// matrix sends it.
    #[test]
    fn every_orientation_lands_upright() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        const W: u32 = 32;
        const H: u32 = 16;
        // Limited-range BT.709 codes of the four colours.
        let codes = [
            [63, 102, 240],
            [173, 42, 26],
            [32, 240, 118],
            [235, 128, 128],
        ];
        let want = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
        let quadrant = |x: u32, y: u32| usize::from(x >= W / 2) + 2 * usize::from(y >= H / 2);
        let planes = (0..3)
            .map(|c| VideoPlane {
                stride: W as usize,
                data: (0..W * H)
                    .map(|i| codes[quadrant(i % W, i / W)][c])
                    .collect(),
            })
            .collect();
        let frame = VideoFrame { pts: None, planes };
        let mut s = shape(
            PixelFormat::Yuv444P,
            W,
            H,
            ColorSignal::from_code_points(1, 1, 1, false),
        );
        let mut pass = YuvPass::new(
            &gpu.device,
            wgpu::TextureFormat::Rgba8Unorm,
            gpu.max_dim,
            gpu.deep,
        );
        for o in (0..8).map(|k| DisplayOrientation::new(k % 4, k >= 4)) {
            s.geometry = VideoGeometry::new().with_orientation(o);
            pass.upload(&gpu.device, &gpu.queue, &frame, s);
            let (dw, dh) = o.output_size(W, H);
            let px = draw(&gpu, &pass, dw, dh);
            let to_screen = DisplayMatrix::from_orientation_in(o, W, H);
            // Away from the seams, which the sampler blends.
            for (x, y) in [
                (2, 2),
                (13, 5),
                (18, 2),
                (30, 6),
                (2, 10),
                (13, 13),
                (18, 10),
                (30, 14),
            ] {
                let (sx, sy) = to_screen.apply(f64::from(x) + 0.5, f64::from(y) + 0.5);
                let at = sy as usize * dw as usize + sx as usize;
                assert_flat(
                    &px[at..=at],
                    want[quadrant(x, y)],
                    &format!("{o:?} ({x}, {y})"),
                );
            }
        }
    }

    /// Wide pixels fill a wider target, and what lies outside the clean
    /// aperture never shows.
    #[test]
    fn pixel_aspect_and_clean_aperture_shape_the_picture() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        let white = flat(PixelFormat::Yuv420P, 16, 16, [235, 128, 128], 0);
        let open = ColorSignal::unspecified();
        let mut pass = YuvPass::new(
            &gpu.device,
            wgpu::TextureFormat::Rgba8Unorm,
            gpu.max_dim,
            gpu.deep,
        );
        let mut s = shape(PixelFormat::Yuv420P, 16, 16, open);
        s.geometry = VideoGeometry::new().with_pixel_aspect(Rational::new(2, 1));
        pass.upload(&gpu.device, &gpu.queue, &white, s);
        assert_flat(&draw(&gpu, &pass, 32, 16), [255; 3], "2:1 pixels");
        // The same picture in a square target: bars above and below.
        let square = draw(&gpu, &pass, 16, 16);
        assert_flat(&square[..4 * 16], [0; 3], "top bar");
        assert_flat(&square[4 * 16..12 * 16], [255; 3], "picture");
        assert_flat(&square[12 * 16..], [0; 3], "bottom bar");

        // White with a black margin of 4 samples that the aperture cuts.
        let mut framed = white;
        for (i, y) in framed.planes[0].data.iter_mut().enumerate() {
            let inside = |v: usize| (4..12).contains(&v);
            if !inside(i % 16) || !inside(i / 16) {
                *y = 16;
            }
        }
        s.geometry =
            VideoGeometry::new().with_clean_aperture(CleanAperture::from_crop(16, 16, 4, 4, 8, 8));
        pass.upload(&gpu.device, &gpu.queue, &framed, s);
        assert_flat(&draw(&gpu, &pass, 8, 8), [255; 3], "aperture");
    }

    /// The picture of `frame` (three planes of `format`) as the two
    /// textures a hardware decoder would leave it in.
    fn two_planes(gpu: &Gpu, frame: &VideoFrame, format: PixelFormat, w: u32, h: u32) -> Biplanar {
        let depth = planar_depth(format).expect("planar");
        let deep = depth.texel_bits == 16;
        let dims = plane_dims(format, w, h);
        // A sample as its texel: deep ones move to the top of the word.
        let texel = |plane: &VideoPlane, x: usize, y: usize| -> Vec<u8> {
            let at = y * plane.stride;
            if deep {
                let s = u16::from_le_bytes([plane.data[at + 2 * x], plane.data[at + 2 * x + 1]]);
                (s << (16 - depth.bits)).to_le_bytes().to_vec()
            } else {
                vec![plane.data[at + x]]
            }
        };
        let texture = |(pw, ph): (u32, u32), format, sources: &[&VideoPlane]| {
            let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: pw,
                    height: ph,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let data: Vec<u8> = (0..ph as usize)
                .flat_map(|y| (0..pw as usize).map(move |x| (x, y)))
                .flat_map(|(x, y)| sources.iter().flat_map(move |p| texel(p, x, y)))
                .collect();
            gpu.queue.write_texture(
                texture.as_image_copy(),
                &data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(data.len() as u32 / ph),
                    rows_per_image: None,
                },
                texture.size(),
            );
            texture
        };
        use wgpu::TextureFormat as T;
        let (luma, chroma) = if deep {
            (T::R16Unorm, T::Rg16Unorm)
        } else {
            (T::R8Unorm, T::Rg8Unorm)
        };
        let p = &frame.planes;
        Biplanar {
            luma: texture(dims[0], luma, &[&p[0]]),
            chroma: texture(dims[1], chroma, &[&p[1], &p[2]]),
            bits: depth.bits,
            pin: None,
        }
    }

    /// Luma and interleaved chroma, at 8 bits and at 10 bits in the top
    /// of 16, show a limited-range red as red like the three-plane
    /// layouts do.
    #[test]
    fn two_plane_pictures_draw_true_colours() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        use PixelFormat as P;
        let bt709 = ColorSignal::from_code_points(1, 1, 1, false);
        for (format, shift) in [
            (P::Yuv420P, 0),
            (P::Yuv422P, 0),
            (P::Yuv444P, 0),
            (P::Yuv420P10Le, 2),
            (P::Yuv422P10Le, 2),
            (P::Yuv444P10Le, 2),
        ] {
            if shift > 0 && !gpu.deep {
                continue;
            }
            for (w, h) in [(64, 48), (33, 17)] {
                let mut pass = YuvPass::new(
                    &gpu.device,
                    wgpu::TextureFormat::Rgba8Unorm,
                    gpu.max_dim,
                    gpu.deep,
                );
                for (codes, want) in [
                    ([63, 102, 240], [255, 0, 0]),
                    ([16, 128, 128], [0, 0, 0]),
                    ([235, 128, 128], [255, 255, 255]),
                ] {
                    let frame = flat(format, w, h, codes.map(|c| c << shift), 6);
                    let picture = two_planes(&gpu, &frame, format, w, h);
                    let s = shape(format, w, h, bt709);
                    pass.show_biplanar(&gpu.device, &gpu.queue, picture, s);
                    let what = format!("two-plane {format:?} {w}x{h} {codes:?}");
                    assert_flat(&draw(&gpu, &pass, w, h), want, &what);
                }
            }
        }
    }

    /// A picture with something in every corner, in three planes.
    fn pattern(format: PixelFormat, w: u32, h: u32) -> VideoFrame {
        let depth = planar_depth(format).expect("planar");
        let top = (1u32 << depth.bits) - 1;
        let planes = plane_dims(format, w, h)
            .into_iter()
            .enumerate()
            .map(|(c, (pw, ph))| {
                let data = (0..ph)
                    .flat_map(|y| (0..pw).map(move |x| (x, y)))
                    .flat_map(|(x, y)| {
                        let v = match c {
                            0 => top * (x + y) / (pw + ph),
                            1 => top / 4 + top / 2 * x / pw,
                            _ => top / 4 + top / 2 * y / ph,
                        };
                        match depth.texel_bits {
                            16 => (v as u16).to_le_bytes().to_vec(),
                            _ => vec![v as u8],
                        }
                    })
                    .collect();
                VideoPlane {
                    stride: (pw * depth.texel_bits / 8) as usize,
                    data,
                }
            })
            .collect();
        VideoFrame { pts: None, planes }
    }

    fn assert_same_picture(a: &[[u8; 4]], b: &[[u8; 4]], what: &str) {
        assert_eq!(a.len(), b.len(), "{what}");
        for (n, (pa, pb)) in a.iter().zip(b).enumerate() {
            for (ca, cb) in pa.iter().zip(pb) {
                assert!(ca.abs_diff(*cb) <= 1, "{what}: pixel {n} {pa:?} != {pb:?}");
            }
        }
    }

    /// The same picture with its 10-bit samples at the top of 16-bit
    /// words, and the label that goes with that; an 8-bit picture as it
    /// is.
    ///
    /// Samples uploaded in the low bits of a 16-bit texel leave the
    /// GPU's filter less than one code of headroom between two of them,
    /// which a steep transfer curve turns into several display codes in
    /// the dark. A decoder buffer has them at the top, so that is the
    /// picture from memory it can be held to within one code, at any
    /// scale. (Limited range only: the two full ranges differ.)
    fn top_aligned(frame: &VideoFrame, format: PixelFormat) -> (VideoFrame, PixelFormat) {
        use PixelFormat as P;
        let wide = match format {
            P::Yuv420P10Le => P::Yuv420P16Le,
            P::Yuv422P10Le => P::Yuv422P16Le,
            P::Yuv444P10Le => P::Yuv444P16Le,
            _ => return (frame.clone(), format),
        };
        let mut frame = frame.clone();
        for plane in &mut frame.planes {
            for word in plane.data.as_chunks_mut::<2>().0 {
                *word = (u16::from_le_bytes(*word) << 6).to_le_bytes();
            }
        }
        (frame, wide)
    }

    /// Whatever the stream says — range, matrix, HDR transfer, crop,
    /// orientation, pixel shape — a picture in two planes is drawn as
    /// the same picture uploaded from memory.
    #[test]
    fn a_two_plane_picture_is_drawn_as_the_same_picture_from_memory() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        use PixelFormat as P;
        let (w, h) = (48, 34);
        let plain = VideoGeometry::new();
        let turned = VideoGeometry::new()
            .with_orientation(DisplayOrientation::new(1, true))
            .with_clean_aperture(CleanAperture::from_crop(w, h, 4, 2, 40, 28))
            .with_pixel_aspect(Rational::new(4, 3));
        let signal = |p, t, m, full| ColorSignal::from_code_points(p, t, m, full);
        let new_pass = || {
            YuvPass::new(
                &gpu.device,
                wgpu::TextureFormat::Rgba8Unorm,
                gpu.max_dim,
                gpu.deep,
            )
        };
        // The stream as labelled, and how the picture is uploaded.
        let compare = |format, signal, geometry, sizes: &[(u32, u32)], as_uploaded: bool| {
            let frame = pattern(format, w, h);
            let mut s = shape(format, w, h, signal);
            s.geometry = geometry;
            let mut buffer = new_pass();
            let picture = two_planes(&gpu, &frame, format, w, h);
            buffer.show_biplanar(&gpu.device, &gpu.queue, picture, s);

            let (frame, uploaded) = match as_uploaded {
                true => (frame, format),
                false => top_aligned(&frame, format),
            };
            let mut memory = new_pass();
            let from_memory = SourceShape {
                format: uploaded,
                ..s
            };
            assert!(memory.direct_layout(&frame, from_memory).is_some());
            memory.upload(&gpu.device, &gpu.queue, &frame, from_memory);
            for &(tw, th) in sizes {
                assert_same_picture(
                    &draw(&gpu, &buffer, tw, th),
                    &draw(&gpu, &memory, tw, th),
                    &format!("{format:?} {signal:?} at {tw}x{th}"),
                );
            }
        };
        let scaled = [(w, h), (96, 96), (31, 57)];
        // 8 bits: SD with nothing stated (BT.601, limited), the JPEG
        // label, full range stated, the identity matrix.
        compare(P::Yuv420P, ColorSignal::unspecified(), plain, &scaled, true);
        compare(
            P::YuvJ420P,
            ColorSignal::unspecified(),
            plain,
            &scaled,
            true,
        );
        compare(P::Yuv422P, signal(1, 1, 1, true), turned, &scaled, true);
        compare(P::Yuv444P, signal(1, 1, 0, false), turned, &scaled, true);
        if !gpu.deep {
            return;
        }
        // 10 bits: SDR, HDR10, HLG and wide-gamut SDR, at any scale.
        compare(
            P::Yuv420P10Le,
            signal(1, 1, 1, false),
            plain,
            &scaled,
            false,
        );
        compare(
            P::Yuv420P10Le,
            signal(9, 16, 9, false),
            turned,
            &scaled,
            false,
        );
        compare(
            P::Yuv420P10Le,
            signal(9, 18, 9, false),
            plain,
            &scaled,
            false,
        );
        compare(
            P::Yuv422P10Le,
            signal(9, 16, 9, false),
            plain,
            &scaled,
            false,
        );
        compare(
            P::Yuv444P10Le,
            signal(9, 14, 9, false),
            turned,
            &scaled,
            false,
        );
        // And sample for sample against the 10-bit upload, where no
        // filter is involved: both ranges.
        let native = [(w, h)];
        compare(
            P::Yuv444P10Le,
            signal(9, 16, 9, false),
            plain,
            &native,
            true,
        );
        compare(P::Yuv444P10Le, signal(9, 16, 9, true), plain, &native, true);
        compare(P::Yuv444P10Le, signal(1, 1, 1, true), plain, &native, true);
    }

    /// Sets a flag when dropped.
    struct Pin(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for Pin {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The decoder buffer behind a two-plane picture is held for as long
    /// as the picture can be drawn, and given back once it is replaced
    /// and the GPU is done with it — or when the pass goes.
    #[test]
    fn a_borrowed_buffer_is_given_back_when_its_picture_is_replaced() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let format = PixelFormat::Yuv420P;
        let s = shape(format, 16, 16, ColorSignal::unspecified());
        let white = flat(format, 16, 16, [235, 128, 128], 0);
        let mut pass = YuvPass::new(
            &gpu.device,
            wgpu::TextureFormat::Rgba8Unorm,
            gpu.max_dim,
            gpu.deep,
        );
        let pinned = || {
            let gone = Arc::new(AtomicBool::new(false));
            let mut picture = two_planes(&gpu, &white, format, 16, 16);
            picture.pin = Some(Box::new(Pin(gone.clone())));
            (picture, gone)
        };
        let (first, first_gone) = pinned();
        pass.show_biplanar(&gpu.device, &gpu.queue, first, s);
        // Drawn twice (a redraw while paused): still held.
        assert_flat(&draw(&gpu, &pass, 16, 16), [255; 3], "first");
        assert_flat(&draw(&gpu, &pass, 16, 16), [255; 3], "redraw");
        assert!(!first_gone.load(Ordering::SeqCst));

        let (second, second_gone) = pinned();
        pass.show_biplanar(&gpu.device, &gpu.queue, second, s);
        // The next submit has the GPU done with every draw of the first.
        assert_flat(&draw(&gpu, &pass, 16, 16), [255; 3], "second");
        assert!(first_gone.load(Ordering::SeqCst), "first buffer still held");
        assert!(!second_gone.load(Ordering::SeqCst));

        // A picture from memory takes its place: given back as well.
        pass.upload(&gpu.device, &gpu.queue, &white, s);
        assert_flat(&draw(&gpu, &pass, 16, 16), [255; 3], "memory");
        assert!(
            second_gone.load(Ordering::SeqCst),
            "second buffer still held"
        );

        let (third, third_gone) = pinned();
        pass.show_biplanar(&gpu.device, &gpu.queue, third, s);
        assert!(!third_gone.load(Ordering::SeqCst));
        drop(pass);
        assert!(third_gone.load(Ordering::SeqCst), "held past the pass");
    }

    /// The pictures of this machine's video chip, bound as textures,
    /// are drawn as their read-back uploaded from memory is. A host
    /// whose decoders keep no picture in a buffer (no video chip) has
    /// nothing to bind and passes.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_decoder_buffer_is_drawn_as_its_read_back() {
        use crate::drivers::metal_surface::{CV_PIXEL_BUFFER, draws_in_place, import};
        use crate::hwaccel::HwAccel;
        use crate::surface_tests::decode_each;
        use oxideav_core::{Error, Frame, SurfaceKind};

        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        assert!(draws_in_place(&gpu.device, CV_PIXEL_BUFFER));
        assert!(!draws_in_place(&gpu.device, SurfaceKind::new("other")));
        let new_pass = || {
            YuvPass::new(
                &gpu.device,
                wgpu::TextureFormat::Rgba8Unorm,
                gpu.max_dim,
                gpu.deep,
            )
        };
        for (clip, _) in crate::surface_tests::clips() {
            let (mut bound, mut memory) = (new_pass(), new_pass());
            let (mut seen, mut drawn) = (0, 0);
            let asked = [CV_PIXEL_BUFFER];
            let decoded = decode_each(&clip, HwAccel::Auto, &asked, |frame, params| {
                seen += 1;
                // Every fourth picture, a dozen of them.
                let Frame::Surface(surface) = frame else {
                    return Ok(());
                };
                if seen % 4 != 1 || drawn == 12 {
                    return Ok(());
                }
                let s = SourceShape {
                    format: params.pixel_format.expect("pixel format"),
                    width: params.width.expect("width"),
                    height: params.height.expect("height"),
                    signal: params.color_signal,
                    geometry: params.geometry,
                };
                let picture = import(&gpu.device, &surface, s, gpu.deep)
                    .unwrap_or_else(|why| panic!("{clip}: not bound: {why}"));
                bound.show_biplanar(&gpu.device, &gpu.queue, picture, s);
                let read_back = surface.to_video_frame().expect("read back");
                let (read_back, uploaded) = top_aligned(&read_back, s.format);
                let from_memory = SourceShape {
                    format: uploaded,
                    ..s
                };
                memory.upload(&gpu.device, &gpu.queue, &read_back, from_memory);
                assert_same_picture(
                    &draw(&gpu, &bound, s.width, s.height),
                    &draw(&gpu, &memory, s.width, s.height),
                    &format!("{clip} at {:?}", surface.pts),
                );
                drawn += 1;
                Ok(())
            });
            match decoded {
                Ok(()) if drawn == 0 => {
                    eprintln!("{clip}: this host's decoder keeps no picture in a buffer")
                }
                Ok(()) => eprintln!("{clip}: {drawn} pictures drawn from their buffers"),
                Err(Error::Unsupported(why)) => {
                    eprintln!("{clip}: no decoder on this host ({why})")
                }
                Err(e) => panic!("{clip}: {e}"),
            }
        }
    }

    /// Not a check but a measurement, for a clip of real size named by
    /// `OXIDEPLAY_BENCH_CLIP` (does nothing without it): decode the clip
    /// with this machine's default decoder order and do for every
    /// picture what showing it costs — hand it to the GPU and draw it at
    /// its own size — into a texture instead of a window, which no
    /// headless session has. `OXIDEPLAY_BENCH_SURFACES=off` has the
    /// decoder copy each picture into memory, as `--surfaces=off` does;
    /// anything else leaves it in the decoder's buffer where this build
    /// can draw from there. Run it under `/usr/bin/time -l` for the
    /// processor time and the peak memory:
    ///
    /// ```sh
    /// OXIDEPLAY_BENCH_CLIP=clip.mp4 OXIDEPLAY_BENCH_SURFACES=off \
    ///     cargo test --release -p oxideplay -- --nocapture --exact \
    ///     drivers::yuv_pass::tests::showing_a_clip_without_a_window
    /// ```
    #[test]
    fn showing_a_clip_without_a_window() {
        use crate::hwaccel::HwAccel;
        use oxideav_core::{Frame, SurfaceKind};

        let Ok(clip) = std::env::var("OXIDEPLAY_BENCH_CLIP") else {
            return;
        };
        let gpu = gpu().expect("a GPU adapter");
        let off = std::env::var("OXIDEPLAY_BENCH_SURFACES").is_ok_and(|v| v == "off");
        let asked: Vec<SurfaceKind> = match off {
            true => Vec::new(),
            false => crate::surfaces::requested(crate::surfaces::Surfaces::Auto, "winit"),
        };
        let mut pass = YuvPass::new(
            &gpu.device,
            wgpu::TextureFormat::Bgra8Unorm,
            gpu.max_dim,
            gpu.deep,
        );
        let mut target = None;
        // Pictures uploaded from memory, and bound where they are.
        let mut shown = [0u32; 2];
        let started = std::time::Instant::now();
        crate::surface_tests::decode_each(&clip, HwAccel::Auto, &asked, |frame, params| {
            let s = SourceShape {
                format: params.pixel_format.expect("pixel format"),
                width: params.width.expect("width"),
                height: params.height.expect("height"),
                signal: params.color_signal,
                geometry: params.geometry,
            };
            match &frame {
                Frame::Video(frame) => {
                    pass.upload(&gpu.device, &gpu.queue, frame, s);
                    shown[0] += 1;
                }
                #[cfg(target_os = "macos")]
                Frame::Surface(surface) => {
                    let picture =
                        crate::drivers::metal_surface::import(&gpu.device, surface, s, gpu.deep)
                            .unwrap_or_else(|why| panic!("not bound: {why}"));
                    pass.show_biplanar(&gpu.device, &gpu.queue, picture, s);
                    shown[1] += 1;
                }
                _ => panic!("a frame that is no picture"),
            }
            let view = target.get_or_insert_with(|| {
                gpu.device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: None,
                        size: wgpu::Extent3d {
                            width: s.width,
                            height: s.height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Bgra8Unorm,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                        view_formats: &[],
                    })
                    .create_view(&Default::default())
            });
            pass.prepare(&gpu.queue, s.width, s.height);
            let mut encoder = gpu.device.create_command_encoder(&Default::default());
            pass.draw(&mut encoder, view);
            gpu.queue.submit(Some(encoder.finish()));
            // One picture at a time, as a display's refresh paces them.
            gpu.device
                .poll(wgpu::PollType::wait_indefinitely())
                .expect("poll");
            Ok(())
        })
        .expect("decode");
        eprintln!(
            "showed {} pictures in {:.2?}: {} uploaded from memory, {} drawn from the decoder's buffers",
            shown[0] + shown[1],
            started.elapsed(),
            shown[0],
            shown[1]
        );
    }

    /// HDR and wide-gamut pictures come out as the `f64` reference of
    /// `tone_map` says, black to the brightest code and with colours
    /// outside BT.709.
    #[test]
    fn hdr_is_drawn_as_the_reference_says() {
        let Some(gpu) = gpu() else {
            eprintln!("no GPU adapter — skipping");
            return;
        };
        let format = PixelFormat::Yuv420P10Le;
        // (Y, Cb, Cr) 10-bit limited-range codes.
        let greys = [64, 100, 250, 448, 573, 651, 722, 800, 940].map(|y| [y, 512, 512]);
        let colours = [
            [313, 387, 789],
            [600, 300, 420],
            [160, 880, 480],
            [448, 400, 640],
            [723, 540, 470],
        ];
        for (p, t) in [(9, 16), (9, 18), (12, 16), (9, 14), (12, 1), (1, 16)] {
            let signal = ColorSignal::from_code_points(p, t, 9, false);
            let map = ToneMap::new(signal);
            let mut pass = YuvPass::new(
                &gpu.device,
                wgpu::TextureFormat::Rgba8Unorm,
                gpu.max_dim,
                gpu.deep,
            );
            for codes in greys.iter().chain(&colours) {
                // The BT.2020 matrix, solved for R, G and B.
                let y = (f64::from(codes[0]) / 4.0 - 16.0) / 219.0;
                let cb = (f64::from(codes[1]) / 4.0 - 128.0) / 224.0;
                let cr = (f64::from(codes[2]) / 4.0 - 128.0) / 224.0;
                let (r, b) = (y + 1.4746 * cr, y + 1.8814 * cb);
                let g = (y - 0.2627 * r - 0.0593 * b) / 0.6780;
                let want = reference::display(&map, [r, g, b]);

                let frame = flat(format, 16, 16, *codes, 0);
                let s = shape(format, 16, 16, signal);
                pass.upload(&gpu.device, &gpu.queue, &frame, s);
                for px in draw(&gpu, &pass, 16, 16) {
                    for (g, w) in px.iter().zip(want) {
                        let off = f64::from(*g) - w * 255.0;
                        assert!(
                            off.abs() <= if gpu.deep { 1.0 } else { 6.0 },
                            "{p}/{t} {codes:?}: {px:?} != {:?}",
                            want.map(|v| v * 255.0)
                        );
                    }
                }
            }
        }
    }
}
