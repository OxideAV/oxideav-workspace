//! SDL2 video output engine. Owns an SDL window + renderer, streams
//! decoded video frames into an RGB or YUV texture, and pumps SDL events
//! (keyboard + close-requested) into [`PlayerEvent`]s.
//!
//! The SDL2 library is loaded + ref-counted through
//! [`crate::drivers::sdl2_root`]; this file never calls `SDL_Init` or
//! `SDL_Quit` directly. The audio side is a separate engine
//! ([`crate::drivers::sdl2_audio::SdlAudioEngine`]); the two can be
//! composed with each other or with non-SDL counterparts via
//! [`crate::drivers::engine::Composite`].

use std::ffi::{CString, c_int, c_void};
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use oxideav_core::{CodecParameters, Error, PixelFormat, Result, VideoFrame, VideoGeometry};

use crate::driver::{PlayerEvent, SeekDir};
use crate::drivers::engine::VideoEngine;
use crate::drivers::placement::Placement;
use crate::drivers::sdl2_loader::{self as ldr, SDL_Event, Sdl2Lib};
use crate::drivers::sdl2_root::{self, SubsystemGuard};
use crate::drivers::video_convert::{checked_plane, to_yuv420p};

struct TextureBundle {
    texture: *mut c_void,
    format: u32,
    width: u32,
    height: u32,
}

pub struct SdlVideoEngine {
    lib: Arc<Sdl2Lib>,
    // Dropped after window/renderer/texture → SDL_QuitSubSystem runs
    // last, matching how SDL itself wants teardown ordered.
    _guard: SubsystemGuard,
    window: *mut c_void,
    renderer: *mut c_void,
    texture: Option<TextureBundle>,
    /// Initial window size — frozen at creation for `info()`; the
    /// real surface size is queried lazily via
    /// `SDL_GetRendererOutputSize` on each present.
    initial_dims: (u32, u32),
    /// Source-side video shape, cached from
    /// [`VideoEngine::set_source_video_params`]. The frame itself no
    /// longer carries `format`, `width`, or `height` — they live on
    /// the stream's `CodecParameters`.
    src_format: PixelFormat,
    src_width: u32,
    src_height: u32,
    src_geometry: VideoGeometry,
}

// The raw pointers never leave this thread in the current player
// design (the main loop calls `present`), but we declare Send so
// `Composite` can carry us as `Box<dyn VideoEngine>`.
unsafe impl Send for SdlVideoEngine {}

impl SdlVideoEngine {
    pub fn new(dims: (u32, u32)) -> Result<Self> {
        let guard = sdl2_root::acquire(sdl2_root::VIDEO_MASK)?;
        let lib = guard.lib().clone();
        let (w, h) = (dims.0.max(1), dims.1.max(1));
        let title = CString::new("oxideplay").unwrap();
        // SAFETY: title is NUL-terminated and lives for the call.
        let window = unsafe {
            (lib.SDL_CreateWindow)(
                title.as_ptr(),
                ldr::SDL_WINDOWPOS_CENTERED,
                ldr::SDL_WINDOWPOS_CENTERED,
                w as c_int,
                h as c_int,
                ldr::SDL_WINDOW_RESIZABLE,
            )
        };
        if window.is_null() {
            return Err(Error::other(format!(
                "SDL_CreateWindow failed: {}",
                lib.last_error()
            )));
        }
        // -1 = first supporting driver; 0 = no extra flags (SDL picks
        // hardware acceleration when it can).
        let renderer = unsafe { (lib.SDL_CreateRenderer)(window, -1, 0) };
        if renderer.is_null() {
            let err = lib.last_error();
            unsafe { (lib.SDL_DestroyWindow)(window) };
            return Err(Error::other(format!("SDL_CreateRenderer failed: {err}")));
        }
        Ok(Self {
            lib,
            _guard: guard,
            window,
            renderer,
            texture: None,
            initial_dims: (w, h),
            // Defaults; overwritten by set_source_video_params before
            // the first frame.
            src_format: PixelFormat::Yuv420P,
            src_width: w,
            src_height: h,
            src_geometry: VideoGeometry::new(),
        })
    }

    fn toggle_fullscreen(&mut self) {
        // SAFETY: window is non-null for the engine's lifetime.
        let flags = unsafe { (self.lib.SDL_GetWindowFlags)(self.window) };
        let next = if flags & ldr::SDL_WINDOW_FULLSCREEN_DESKTOP != 0 {
            0
        } else {
            ldr::SDL_WINDOW_FULLSCREEN_DESKTOP
        };
        unsafe {
            (self.lib.SDL_SetWindowFullscreen)(self.window, next);
        }
    }
}

impl Drop for SdlVideoEngine {
    fn drop(&mut self) {
        if let Some(tb) = self.texture.take() {
            unsafe { (self.lib.SDL_DestroyTexture)(tb.texture) };
        }
        if !self.renderer.is_null() {
            unsafe { (self.lib.SDL_DestroyRenderer)(self.renderer) };
        }
        if !self.window.is_null() {
            unsafe { (self.lib.SDL_DestroyWindow)(self.window) };
        }
    }
}

impl VideoEngine for SdlVideoEngine {
    fn present(&mut self, frame: &VideoFrame) -> Result<()> {
        // Stream-level shape (pixel format + dims) lives on the cached
        // `src_*` fields, not on the frame.
        let w = self.src_width;
        let h = self.src_height;
        let fmt = self.src_format;
        if w == 0 || h == 0 {
            return Ok(());
        }
        let format = sdl_pixel_format(fmt);
        let width = c_int::try_from(w).map_err(|_| Error::invalid("SDL texture width"))?;
        let height = c_int::try_from(h).map_err(|_| Error::invalid("SDL texture height"))?;
        let need_new = self
            .texture
            .as_ref()
            .is_none_or(|tb| (tb.width, tb.height, tb.format) != (w, h, format));
        if need_new {
            if let Some(old) = self.texture.take() {
                unsafe { (self.lib.SDL_DestroyTexture)(old.texture) };
            }
            let tex = unsafe {
                (self.lib.SDL_CreateTexture)(
                    self.renderer,
                    format,
                    ldr::SDL_TEXTUREACCESS_STREAMING,
                    width,
                    height,
                )
            };
            if tex.is_null() {
                return Err(Error::other(format!(
                    "SDL_CreateTexture failed: {}",
                    self.lib.last_error()
                )));
            }
            self.texture = Some(TextureBundle {
                texture: tex,
                format,
                width: w,
                height: h,
            });
        }

        if let Some(tb) = self.texture.as_ref() {
            let pitch = |p: &oxideav_core::VideoPlane| {
                c_int::try_from(p.stride).map_err(|_| Error::invalid("SDL texture pitch"))
            };
            // SDL takes the source pitch in bytes. Keep the original buffers
            // alive until the synchronous update returns.
            let (call, rc) = if format == ldr::SDL_PIXELFORMAT_IYUV {
                let picture = to_yuv420p(frame, fmt, w, h)?;
                let [y, u, v, ..] = picture.image_planes() else {
                    return Err(Error::invalid("incomplete IYUV picture"));
                };
                // SAFETY: to_yuv420p checked each visible rectangle and
                // the texture matches the frame size and format.
                ("SDL_UpdateYUVTexture", unsafe {
                    (self.lib.SDL_UpdateYUVTexture)(
                        tb.texture,
                        ptr::null(),
                        y.data.as_ptr(),
                        pitch(y)?,
                        u.data.as_ptr(),
                        pitch(u)?,
                        v.data.as_ptr(),
                        pitch(v)?,
                    )
                })
            } else {
                let bytes = fmt
                    .plane_row_bytes(0, w)
                    .ok_or_else(|| Error::invalid("RGB row width"))?;
                let rgb = checked_plane(frame, 0, bytes, h as usize)?;
                // SAFETY: checked_plane covers every visible byte, including
                // the last row, in the packed format used by this texture.
                ("SDL_UpdateTexture", unsafe {
                    (self.lib.SDL_UpdateTexture)(
                        tb.texture,
                        ptr::null(),
                        rgb.data.as_ptr().cast(),
                        pitch(rgb)?,
                    )
                })
            };
            if rc != 0 {
                return Err(Error::other(format!(
                    "{call} failed: {}",
                    self.lib.last_error()
                )));
            }
            let mut out_w: c_int = 0;
            let mut out_h: c_int = 0;
            unsafe {
                (self.lib.SDL_GetRendererOutputSize)(self.renderer, &mut out_w, &mut out_h);
            }
            let blit = Blit::new(w, h, &self.src_geometry, out_w, out_h);
            unsafe {
                (self.lib.SDL_RenderClear)(self.renderer);
                (self.lib.SDL_RenderCopyEx)(
                    self.renderer,
                    tb.texture,
                    &blit.src,
                    &blit.dst,
                    blit.angle,
                    ptr::null(),
                    blit.flip,
                );
                (self.lib.SDL_RenderPresent)(self.renderer);
            }
        }
        Ok(())
    }

    fn poll_events(&mut self) -> Vec<PlayerEvent> {
        let mut out = Vec::new();
        loop {
            let mut ev = SDL_Event::zeroed();
            let got = unsafe { (self.lib.SDL_PollEvent)(&mut ev as *mut _) };
            if got == 0 {
                break;
            }
            match ev.r#type {
                ldr::SDL_QUIT => out.push(PlayerEvent::Quit),
                ldr::SDL_KEYDOWN => {
                    let key = unsafe { ev.as_key() };
                    if key.keysym.sym == ldr::SDLK_f {
                        self.toggle_fullscreen();
                    } else if let Some(pe) = map_sdl_key(key.keysym.sym, key.keysym.r#mod) {
                        out.push(pe);
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn info(&self) -> String {
        // SDL2 hides the renderer choice behind its own heuristic
        // (SDL_GetRendererInfo would tell us "opengl" / "direct3d" /
        // "software" / "metal" but the loader doesn't bind that
        // entry point today). Keep the banner honest: just the
        // backend name, initial window size and active upload format.
        let (w, h) = self.initial_dims;
        let layout = match sdl_pixel_format(self.src_format) {
            ldr::SDL_PIXELFORMAT_RGB24 => "RGB24",
            ldr::SDL_PIXELFORMAT_RGBA32 => "RGBA32",
            _ => "IYUV (4:2:0)",
        };
        format!("sdl2  window: {w}x{h}  upload: {layout}")
    }

    fn set_source_video_params(&mut self, params: &CodecParameters) {
        if let Some(f) = params.pixel_format {
            self.src_format = f;
        }
        if let Some(w) = params.width
            && w > 0
        {
            self.src_width = w;
        }
        if let Some(h) = params.height
            && h > 0
        {
            self.src_height = h;
        }
        self.src_geometry = params.geometry;
    }
}

fn sdl_pixel_format(fmt: PixelFormat) -> u32 {
    match fmt {
        PixelFormat::Rgb24 => ldr::SDL_PIXELFORMAT_RGB24,
        PixelFormat::Rgba => ldr::SDL_PIXELFORMAT_RGBA32,
        _ => ldr::SDL_PIXELFORMAT_IYUV,
    }
}

/// Arguments of the `SDL_RenderCopyEx` that shows a picture upright.
#[derive(Debug, PartialEq)]
struct Blit {
    /// Shown part of the picture, in whole samples.
    src: ldr::SDL_Rect,
    /// Where it goes before the turn; SDL turns it around its centre.
    dst: ldr::SDL_Rect,
    angle: f64,
    flip: c_int,
}

impl Blit {
    /// Fit a `w × h` picture into an `out_w × out_h` output. SDL mirrors,
    /// then turns clockwise, like core's `DisplayOrientation`;
    /// a matrix that is not one of its eight is ignored here.
    fn new(w: u32, h: u32, geometry: &VideoGeometry, out_w: c_int, out_h: c_int) -> Self {
        let turn = geometry.orientation().unwrap_or_default();
        let upright = Placement::new(w, h, &geometry.with_orientation(turn));
        let [left, top, width, height] = upright.crop;
        let edge = |v: f64| v.round() as c_int;
        let src = ldr::SDL_Rect {
            x: edge(left),
            y: edge(top),
            w: (edge(left + width) - edge(left)).max(1),
            h: (edge(top + height) - edge(top)).max(1),
        };
        let zoom = (f64::from(out_w) / upright.size.0).min(f64::from(out_h) / upright.size.1);
        let (mut dw, mut dh) = (edge(upright.size.0 * zoom), edge(upright.size.1 * zoom));
        if turn.swaps_dimensions() {
            (dw, dh) = (dh, dw);
        }
        Self {
            src,
            dst: ldr::SDL_Rect {
                x: (out_w - dw) / 2,
                y: (out_h - dh) / 2,
                w: dw,
                h: dh,
            },
            angle: f64::from(turn.degrees_cw()),
            flip: if turn.is_mirrored() {
                ldr::SDL_FLIP_HORIZONTAL
            } else {
                ldr::SDL_FLIP_NONE
            },
        }
    }
}

fn map_sdl_key(sym: i32, modmask: u16) -> Option<PlayerEvent> {
    let shift = (modmask & ldr::KMOD_SHIFT) != 0;
    match sym {
        x if x == ldr::SDLK_q || x == ldr::SDLK_ESCAPE => Some(PlayerEvent::Quit),
        x if x == ldr::SDLK_SPACE => Some(PlayerEvent::TogglePause),
        x if x == ldr::SDLK_LEFT => {
            let d = if shift {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(5)
            };
            Some(PlayerEvent::SeekRelative(d, SeekDir::Back))
        }
        x if x == ldr::SDLK_RIGHT => {
            let d = if shift {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(5)
            };
            Some(PlayerEvent::SeekRelative(d, SeekDir::Forward))
        }
        x if x == ldr::SDLK_UP => Some(PlayerEvent::VolumeDelta(5)),
        x if x == ldr::SDLK_DOWN => Some(PlayerEvent::VolumeDelta(-5)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::{CleanAperture, DisplayOrientation, Rational};

    /// Run with SDL_VIDEODRIVER=dummy SDL_RENDER_DRIVER=software in a
    /// dedicated test process so other SDL clients keep their driver.
    #[test]
    #[ignore = "needs the SDL2 shared library and a video driver"]
    fn switches_texture_layout_at_constant_size() {
        use oxideav_core::VideoPlane;
        let mut engine = SdlVideoEngine::new((7, 5)).unwrap();
        let plane = |stride: usize, rows| VideoPlane {
            stride,
            data: vec![100; stride * rows],
        };
        for fmt in [
            PixelFormat::Rgb24,
            PixelFormat::Yuv420P,
            PixelFormat::Rgba,
            PixelFormat::Gray8,
            PixelFormat::Rgb24,
        ] {
            engine.src_format = fmt;
            let planes = match fmt {
                PixelFormat::Rgb24 => vec![plane(24, 5)],
                PixelFormat::Rgba => vec![plane(32, 5)],
                PixelFormat::Gray8 => vec![plane(8, 5)],
                _ => vec![plane(8, 5), plane(6, 3), plane(8, 3)],
            };
            engine
                .present(&VideoFrame { pts: None, planes })
                .unwrap_or_else(|e| panic!("{fmt:?}: {e}"));
        }
    }

    fn rect(x: c_int, y: c_int, w: c_int, h: c_int) -> ldr::SDL_Rect {
        ldr::SDL_Rect { x, y, w, h }
    }

    #[test]
    fn the_picture_is_placed_upright_and_in_proportion() {
        let open = VideoGeometry::new();
        // (geometry, output, src, dst, angle, flip)
        for (g, out, src, dst, angle, flip) in [
            (
                open,
                (800, 360),
                (0, 0, 640, 360),
                (80, 0, 640, 360),
                0.0,
                0,
            ),
            // 360 × 640 once turned: 180 × 320 here, laid out unturned
            // around the same centre.
            (
                open.with_orientation(DisplayOrientation::rotated_cw(1)),
                (600, 320),
                (0, 0, 640, 360),
                (140, 70, 320, 180),
                90.0,
                0,
            ),
            (
                open.with_orientation(DisplayOrientation::flipped_vertically()),
                (640, 360),
                (0, 0, 640, 360),
                (0, 0, 640, 360),
                180.0,
                1,
            ),
            (
                open.with_pixel_aspect(Rational::new(3, 2)),
                (960, 400),
                (0, 0, 640, 360),
                (0, 20, 960, 360),
                0.0,
                0,
            ),
            (
                open.with_clean_aperture(CleanAperture::from_crop(640, 360, 80, 4, 480, 352)),
                (480, 352),
                (80, 4, 480, 352),
                (0, 0, 480, 352),
                0.0,
                0,
            ),
        ] {
            let want = Blit {
                src: rect(src.0, src.1, src.2, src.3),
                dst: rect(dst.0, dst.1, dst.2, dst.3),
                angle,
                flip,
            };
            assert_eq!(Blit::new(640, 360, &g, out.0, out.1), want, "{g:?}");
        }
    }
}
