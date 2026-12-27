//! wgpu-backed video renderer for the winit driver.
//!
//! Owns the device and the window surface; the picture itself is drawn
//! by [`YuvPass`] (plane upload, YUV → RGB, letterbox) and the egui
//! overlay goes on top in a second pass.

use std::sync::Arc;

use crate::driver::Shown;
use crate::drivers::placement::Placement;
#[cfg(oxideplay_egui)]
use crate::drivers::winit_overlay::OverlayUi;
use crate::drivers::yuv_pass::{SourceShape, YuvPass, samples_deep_textures, wanted_features};
use oxideav_core::{
    CodecParameters, ColorSignal, Error, PixelFormat, Result, SurfaceFrame, SurfaceKind,
    VideoFrame, VideoGeometry,
};

pub struct VideoRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    surface_cfg: wgpu::SurfaceConfiguration,
    yuv: YuvPass,
    /// The window we render into. Kept so the overlay can ask for
    /// scale factor + winit input each frame.
    window: Arc<winit::window::Window>,
    /// On-screen UI overlay (egui + egui-wgpu). Painted after the
    /// YUV pass each frame. Only present when the `egui` cargo
    /// feature is on.
    #[cfg(oxideplay_egui)]
    overlay: Option<OverlayUi>,
    /// Adapter-reported maximum texture dimension. Surface width/height
    /// (and the picture textures) are clamped to this so that going
    /// fullscreen on a display larger than the GPU's limit — e.g.
    /// 4 K monitors with an adapter that reports 2048 — doesn't panic
    /// inside `surface.configure`.
    max_texture_dim: u32,
    /// One-line description of the wgpu adapter + backend + surface
    /// format. Captured once at init so the startup banner can quote
    /// it without stashing the whole `AdapterInfo`.
    adapter_summary: String,
    /// Source-side video shape, cached from
    /// `set_source_video_params`. The frame itself no longer carries
    /// `format` / `width` / `height` — they live on the stream's
    /// `CodecParameters`, like the colour signal and the geometry.
    source: SourceShape,
    /// One-shot guard of the "surface read back" notice.
    #[cfg(target_os = "macos")]
    warned_read_back: bool,
}

impl VideoRenderer {
    /// Build a wgpu device + surface on `window`, configured to the
    /// window's inner size. `window` is held as an `Arc` so `wgpu` can
    /// own a `'static` surface without us giving up the handle.
    pub fn new(window: Arc<winit::window::Window>) -> Result<Self> {
        pollster::block_on(Self::new_async(window))
    }

    async fn new_async(window: Arc<winit::window::Window>) -> Result<Self> {
        let size = window.inner_size();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            flags: wgpu::InstanceFlags::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options: wgpu::BackendOptions::default(),
            display: None,
        });
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| Error::other(format!("wgpu: create_surface: {e}")))?;

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::default(),
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            })
            .await
            .map_err(|e| Error::other(format!("wgpu: no suitable adapter: {e}")))?;
        let adapter_info = adapter.get_info();
        let device_type = format!("{:?}", adapter_info.device_type).to_lowercase();
        let backend = format!("{:?}", adapter_info.backend).to_lowercase();
        // Cached summary for WinitVideoEngine::info(). Surface format
        // is added below once we pick it.
        let adapter_summary_base = format!(
            "{} ({}, {})",
            if adapter_info.name.is_empty() {
                "<unnamed adapter>".to_string()
            } else {
                adapter_info.name.clone()
            },
            device_type,
            backend
        );

        // Use the adapter's native limits rather than the
        // `downlevel_defaults` preset — the latter caps max texture
        // dimension at 2048, which is smaller than any 4 K display
        // surface wants to be once the user clicks the fullscreen
        // button.
        let adapter_limits = adapter.limits();
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("oxideplay-device"),
                required_features: wanted_features(&adapter),
                required_limits: adapter_limits.clone(),
                memory_hints: wgpu::MemoryHints::default(),
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                trace: wgpu::Trace::Off,
            })
            .await
            .map_err(|e| Error::other(format!("wgpu: request_device: {e}")))?;
        let max_texture_dim = adapter_limits.max_texture_dimension_2d;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .unwrap_or(caps.formats[0]);
        let surface_cfg = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.clamp(1, max_texture_dim),
            height: size.height.clamp(1, max_texture_dim),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
        };
        surface.configure(&device, &surface_cfg);

        let yuv = YuvPass::new(
            &device,
            format,
            max_texture_dim,
            samples_deep_textures(&adapter),
        );

        let adapter_summary = format!(
            "gpu: {}  surface: {}x{} {:?}",
            adapter_summary_base, surface_cfg.width, surface_cfg.height, format
        );

        // Build the egui overlay against the same device + surface
        // format. Falls back to None if the egui feature is off.
        #[cfg(oxideplay_egui)]
        let overlay = Some(OverlayUi::new(&device, format, &window));

        Ok(Self {
            device,
            queue,
            surface,
            surface_cfg,
            yuv,
            window,
            #[cfg(oxideplay_egui)]
            overlay,
            max_texture_dim,
            adapter_summary,
            // Defaults; overwritten by set_source_video_params before
            // the first render() call.
            source: SourceShape {
                format: PixelFormat::Yuv420P,
                width: 0,
                height: 0,
                signal: ColorSignal::unspecified(),
                geometry: VideoGeometry::new(),
            },
            #[cfg(target_os = "macos")]
            warned_read_back: false,
        })
    }

    /// The kinds of surface picture [`render_surface`](Self::render_surface)
    /// draws from the decoder's own buffer: on macOS a VideoToolbox
    /// pixel buffer, when wgpu draws with Metal. None anywhere else.
    pub fn accepted_surfaces(&self) -> Vec<SurfaceKind> {
        #[cfg(target_os = "macos")]
        {
            use crate::drivers::metal_surface::{CV_PIXEL_BUFFER, draws_in_place};
            if draws_in_place(&self.device, CV_PIXEL_BUFFER) {
                return vec![CV_PIXEL_BUFFER];
            }
        }
        Vec::new()
    }

    /// Show a picture that is still in the decoder's buffer: bound as
    /// textures where that is possible, read back into memory and
    /// uploaded like any other frame where it is not. `None` when the
    /// window takes no picture right now.
    pub fn render_surface(&mut self, surface: &SurfaceFrame) -> Result<Option<Shown>> {
        let Some(target) = self.acquire()? else {
            return Ok(None);
        };
        #[cfg(target_os = "macos")]
        match crate::drivers::metal_surface::import(
            &self.device,
            surface,
            self.source,
            self.yuv.deep_textures(),
        ) {
            Ok(picture) => {
                self.yuv
                    .show_biplanar(&self.device, &self.queue, picture, self.source);
                self.compose(target);
                return Ok(Some(Shown::InPlace));
            }
            Err(why) if !self.warned_read_back => {
                eprintln!("oxideplay: pictures are copied out of the decoder's buffers: {why}");
                self.warned_read_back = true;
            }
            Err(_) => {}
        }
        let frame = surface.to_video_frame()?;
        self.yuv
            .upload(&self.device, &self.queue, &frame, self.source);
        self.compose(target);
        Ok(Some(Shown::Copied))
    }

    /// Cache the stream-level source shape (off
    /// [`CodecParameters`]) so `render()` knows how to read the planes.
    /// The frame itself no longer carries these.
    pub fn set_source_video_params(&mut self, params: &CodecParameters) {
        if let Some(f) = params.pixel_format {
            self.source.format = f;
        }
        if let Some(w) = params.width
            && w > 0
        {
            self.source.width = w;
        }
        if let Some(h) = params.height
            && h > 0
        {
            self.source.height = h;
        }
        self.source.signal = params.color_signal;
        self.source.geometry = params.geometry;
    }

    /// Size of the source once upright, in square pixels; `None` before
    /// [`set_source_video_params`](Self::set_source_video_params) gave it
    /// one.
    pub fn display_size(&self) -> Option<(f64, f64)> {
        let SourceShape {
            width,
            height,
            geometry,
            ..
        } = self.source;
        (width > 0 && height > 0).then(|| Placement::new(width, height, &geometry).size)
    }

    /// Push the latest player snapshot to the overlay UI.
    #[cfg(oxideplay_egui)]
    pub fn set_overlay_state(&mut self, state: crate::driver::OverlayState) {
        if let Some(o) = self.overlay.as_mut() {
            o.set_state(state);
        }
    }

    /// Forward a winit event to the overlay UI. Returns `true` when
    /// the overlay consumed the event (so the engine should suppress
    /// its own keybinding handling for this event).
    #[cfg(oxideplay_egui)]
    pub fn overlay_on_event(&mut self, event: &winit::event::WindowEvent) -> bool {
        match self.overlay.as_mut() {
            Some(o) => o.on_window_event(&self.window, event),
            None => false,
        }
    }

    /// Drain UI-emitted PlayerEvents (button clicks, slider changes).
    #[cfg(oxideplay_egui)]
    pub fn overlay_take_events(&mut self) -> Vec<crate::driver::PlayerEvent> {
        self.overlay
            .as_mut()
            .map(|o| o.take_events())
            .unwrap_or_default()
    }

    /// Human-readable summary of the GPU adapter + backend + initial
    /// surface format. Frozen at init so resizes don't churn it.
    pub fn adapter_summary(&self) -> &str {
        &self.adapter_summary
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.surface_cfg.width = width.clamp(1, self.max_texture_dim);
        self.surface_cfg.height = height.clamp(1, self.max_texture_dim);
        self.surface.configure(&self.device, &self.surface_cfg);
    }

    /// Show `frame`.
    ///
    /// The surface comes first: a window that is hidden, minimised or on
    /// another Space hands out no texture, and planes written to the
    /// queue without a submit would pile up in wgpu's staging memory for
    /// as long as it stays so.
    pub fn render(&mut self, frame: &VideoFrame) -> Result<()> {
        let Some(target) = self.acquire()? else {
            return Ok(());
        };
        self.yuv
            .upload(&self.device, &self.queue, frame, self.source);
        self.compose(target);
        Ok(())
    }

    /// Show the last picture again, with the overlay in its current
    /// state. Called while paused so the user can still interact with
    /// the seek bar and other controls, and so a resize re-fits the
    /// picture. The surface texture is a fresh one whose previous
    /// contents are undefined, hence the full redraw.
    #[cfg(oxideplay_egui)]
    pub fn redraw(&mut self) -> Result<()> {
        if let Some(target) = self.acquire()? {
            self.compose(target);
        }
        Ok(())
    }

    /// The next surface texture; `None` when this frame should be
    /// skipped (window hidden, or a transient timeout).
    fn acquire(&mut self) -> Result<Option<wgpu::SurfaceTexture>> {
        use wgpu::CurrentSurfaceTexture as Current;
        let mut current = self.surface.get_current_texture();
        if matches!(current, Current::Outdated | Current::Lost) {
            self.surface.configure(&self.device, &self.surface_cfg);
            current = self.surface.get_current_texture();
        }
        match current {
            Current::Success(t) | Current::Suboptimal(t) => Ok(Some(t)),
            Current::Timeout | Current::Occluded => Ok(None),
            other => Err(Error::other(format!(
                "wgpu: acquire surface texture: {other:?}"
            ))),
        }
    }

    /// Picture, then overlay, then present.
    fn compose(&mut self, target: wgpu::SurfaceTexture) {
        let screen_size = (self.surface_cfg.width, self.surface_cfg.height);
        let view = target
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("yuv-encoder"),
            });
        self.yuv.prepare(&self.queue, screen_size.0, screen_size.1);
        self.yuv.draw(&mut encoder, &view);

        // Overlay paints into the same surface texture in a second
        // render pass with `LoadOp::Load` so the YUV output stays
        // intact underneath the egui meshes.
        #[cfg(oxideplay_egui)]
        if let Some(o) = self.overlay.as_mut() {
            o.paint(
                &self.device,
                &self.queue,
                &mut encoder,
                &self.window,
                &view,
                screen_size,
            );
        }

        self.queue.submit(Some(encoder.finish()));
        target.present();
    }
}
