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

/// Floats in the uniform block (eleven `vec4<f32>`).
const UNIFORM_FLOATS: usize = 44;

pub struct YuvPass {
    /// Draws SDR BT.709 pictures.
    plain: wgpu::RenderPipeline,
    /// Draws everything that needs its [`ToneMap`].
    tone_mapped: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform_buffer: wgpu::Buffer,
    /// Adapter limit on a texture side.
    max_texture_dim: u32,
    /// `R16Unorm` can be created and linearly filtered.
    deep_textures: bool,
    planes: Option<PlaneSet>,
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
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("yuv-pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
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
            self.ensure_planes(device, layout);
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
            self.ensure_planes(device, layout);
            self.write_planes(queue, layout, &planes);
            self.rows = yuv_to_rgb_rows(range, matrix, SampleDepth::EIGHT);
            self.chroma_scale = chroma_scale(PixelFormat::Yuv420P, pw, ph);
        }
        self.tone_map = ToneMap::new(signal);
        self.placement = Placement::new(w, h, &shape.geometry);
        let [left, top, width, height] = self.placement.crop;
        let (w, h) = (f64::from(w), f64::from(h));
        self.crop = [left / w, top / h, width / w, height / h].map(|v| v as f32);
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
        if let Some(planes) = self.planes.as_ref() {
            pass.set_pipeline(if self.tone_map.curve == Curve::AsIs {
                &self.plain
            } else {
                &self.tone_mapped
            });
            pass.set_bind_group(0, &planes.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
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
    fn ensure_planes(&mut self, device: &wgpu::Device, layout: PlaneLayout) {
        if self.planes.as_ref().is_some_and(|p| p.layout == layout) {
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
        let view_entry = |binding: usize| wgpu::BindGroupEntry {
            binding: binding as u32,
            resource: wgpu::BindingResource::TextureView(&views[binding]),
        };
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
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
        });
        self.planes = Some(PlaneSet {
            layout,
            textures,
            bind_group,
        });
    }

    fn write_planes(&self, queue: &wgpu::Queue, layout: PlaneLayout, planes: &[VideoPlane]) {
        let Some(set) = self.planes.as_ref() else {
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
    let (y, u, v) = to_yuv420p(frame, shape.format, w, h);
    let dims = plane_dims(PixelFormat::Yuv420P, w, h);
    let plane = |data: Vec<u8>, (pw, _): (u32, u32)| VideoPlane {
        stride: pw as usize,
        data,
    };
    let longest = w.max(h);
    if longest <= max_dim {
        return Some((
            [plane(y, dims[0]), plane(u, dims[1]), plane(v, dims[2])],
            w,
            h,
        ));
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
    let shrink = |src: &[u8], from: (u32, u32), to: (u32, u32)| {
        plane(box_downsample(src, from.0 as usize, to, scale as usize), to)
    };
    Some((
        [
            shrink(&y, dims[0], out[0]),
            shrink(&u, dims[1], out[1]),
            shrink(&v, dims[2], out[2]),
        ],
        new_w,
        new_h,
    ))
}

/// Integer-factor box filter: each output byte averages one
/// `factor × factor` block of the `src_w`-wide input plane.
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
