//! winit + wgpu video output engine.
//!
//! Extracted from the old combined `winit_driver.rs`. Owns the winit
//! `EventLoop` plus a [`VideoRenderer`] (wgpu YUV→RGB) inside its own
//! `ApplicationHandler`. `poll_events` pumps the event loop
//! non-blocking; `present` renders through wgpu. Audio is a separate
//! concern handled by [`crate::drivers::sysaudio_ao::SysAudioEngine`]
//! (or any other [`AudioEngine`]).

use std::sync::Arc;
use std::time::Duration;

use oxideav_core::{CodecParameters, Error, Result, SurfaceFrame, SurfaceKind, VideoFrame};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};
use winit::platform::pump_events::{EventLoopExtPumpEvents, PumpStatus};
use winit::window::{Fullscreen, Window, WindowAttributes, WindowId};

use crate::driver::{OverlayState, PlayerEvent, SeekDir, Shown};
use crate::drivers::engine::VideoEngine;
use crate::drivers::placement::window_size;
use crate::drivers::winit_video::VideoRenderer;

pub struct WinitVideoEngine {
    /// Taken out of the `Option` on first use. winit requires the
    /// event loop to be pumped from the same thread that created it.
    event_loop: Option<EventLoop<()>>,
    app: WinitApp,
    /// Requested content dimensions, remembered so `info()` can show
    /// them even before `resumed()` has run and the renderer exists.
    requested_dims: Option<(u32, u32)>,
}

struct WinitApp {
    /// Initialized lazily inside `resumed()` — on macOS and some
    /// Wayland configurations the window handle is only valid after
    /// the platform signals `Resumed`.
    window: Option<Arc<Window>>,
    video: Option<VideoRenderer>,
    /// Size the upright picture is shown at, as far as the container
    /// tells; the window opens with it.
    video_dims: Option<(u32, u32)>,
    /// A picture has been shown: from here on the window size is the
    /// user's.
    presented: bool,
    /// Accumulated PlayerEvents — drained by
    /// `WinitVideoEngine::poll_events`.
    pending: Vec<PlayerEvent>,
    /// Set by `window_event` when the user closes the window; also
    /// translated into a `PlayerEvent::Quit`.
    quit: bool,
    /// Source-stream `CodecParameters` queued by the engine via
    /// [`VideoEngine::set_source_video_params`]. Applied to the
    /// `VideoRenderer` as soon as `resumed()` brings it up. Stored
    /// (rather than dropped on the floor) because the engine pushes
    /// these once at stream open, which can be before the first
    /// `Resumed` event creates the renderer.
    pending_video_params: Option<CodecParameters>,
}

impl WinitVideoEngine {
    pub fn new(video_dims: Option<(u32, u32)>) -> Result<Self> {
        let mut event_loop =
            EventLoop::new().map_err(|e| Error::other(format!("winit: EventLoop::new: {e}")))?;
        let mut app = WinitApp {
            window: None,
            video: None,
            video_dims,
            presented: false,
            pending: Vec::new(),
            quit: false,
            pending_video_params: None,
        };
        // Prime the event loop once so `resumed()` fires and the
        // window + wgpu renderer are actually constructed before we
        // hand the engine back. Without this, `info()` would only
        // know "winit is about to start"; the adapter/GPU summary
        // wouldn't be available until the first `poll_events` tick.
        // On X11/Wayland/Windows this fires Resumed on first pump;
        // on macOS a Resumed event is scheduled by AppKit too.
        let _ = event_loop.pump_app_events(Some(Duration::ZERO), &mut app);
        Ok(Self {
            event_loop: Some(event_loop),
            app,
            requested_dims: video_dims,
        })
    }
}

// winit keeps a bunch of non-Send state on the app struct (window
// handles, event loops); we don't actually move this across threads,
// but `Box<dyn VideoEngine>` needs `Send` for `Composite`. In practice
// the player only touches the engine from the main thread — this impl
// is a marker to satisfy the trait, not a claim of real Send safety.
unsafe impl Send for WinitVideoEngine {}

impl ApplicationHandler for WinitApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let mut attrs = WindowAttributes::default().with_title("oxideplay");
        if let Some((w, h)) = self.video_dims {
            let monitor = event_loop
                .primary_monitor()
                .or_else(|| event_loop.available_monitors().next())
                .map(|m| m.size().into());
            let (w, h) = window_size((f64::from(w), f64::from(h)), monitor);
            attrs = attrs.with_inner_size(winit::dpi::PhysicalSize::new(w, h));
        }
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("oxideplay: create_window failed: {e}");
                self.quit = true;
                self.pending.push(PlayerEvent::Quit);
                return;
            }
        };
        let video = match VideoRenderer::new(window.clone()) {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("oxideplay: wgpu init failed: {e}");
                self.quit = true;
                self.pending.push(PlayerEvent::Quit);
                None
            }
        };
        self.window = Some(window);
        self.video = video;
        // Now that the renderer exists, flush any source params that
        // arrived before resumed() ran.
        if let (Some(v), Some(p)) = (self.video.as_mut(), self.pending_video_params.as_ref()) {
            v.set_source_video_params(p);
        }
        self.follow_display_size();
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // Forward to the overlay UI first so it can track the cursor
        // (auto-hide policy) and consume clicks landing on its
        // controls. The overlay returns true when egui used the event
        // — we then suppress our own key/keybind handling for the
        // same event. Mouse events always pass through; only
        // KeyboardInput is suppressed.
        #[cfg(oxideplay_egui)]
        let overlay_consumed = self
            .video
            .as_mut()
            .map(|v| v.overlay_on_event(&event))
            .unwrap_or(false);
        #[cfg(not(oxideplay_egui))]
        let overlay_consumed = false;

        match event {
            WindowEvent::CloseRequested => {
                self.quit = true;
                self.pending.push(PlayerEvent::Quit);
            }
            WindowEvent::Resized(size) => {
                if let Some(v) = self.video.as_mut() {
                    v.resize(size.width, size.height);
                }
            }
            WindowEvent::KeyboardInput { event: key, .. }
                if key.state == ElementState::Pressed && !key.repeat =>
            {
                if overlay_consumed {
                    // Avoid double-firing: egui already handled it
                    // (e.g. the user typed in a focused text input,
                    // though we don't have any today — keep the
                    // guard for future-proofing).
                    return;
                }
                // F toggles borderless fullscreen. Handled locally —
                // the player core has no business knowing about window
                // chrome. Check the logical key so AZERTY/DVORAK
                // layouts bind the letter F rather than the physical
                // position of "f" on a US keyboard.
                if is_logical_char(&key, 'f') {
                    if let Some(w) = self.window.as_ref() {
                        let next = if w.fullscreen().is_some() {
                            None
                        } else {
                            Some(Fullscreen::Borderless(None))
                        };
                        w.set_fullscreen(next);
                    }
                } else if let Some(pe) = map_key(&key) {
                    self.pending.push(pe);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _: &ActiveEventLoop) {}
}

impl WinitApp {
    /// Until the first picture is up, bring the window to the size the
    /// stream is shown at. The decoder can correct what the container
    /// said (cropping, a pixel aspect ratio only the bitstream has), and
    /// that arrives together with its first picture.
    fn follow_display_size(&mut self) {
        let (Some(window), Some(video)) = (self.window.as_ref(), self.video.as_mut()) else {
            return;
        };
        if self.presented || window.fullscreen().is_some() || window.is_maximized() {
            return;
        }
        let Some(size) = video.display_size() else {
            return;
        };
        let monitor = window.current_monitor().map(|m| m.size().into());
        let wanted = winit::dpi::PhysicalSize::from(window_size(size, monitor));
        if wanted != window.inner_size()
            && let Some(got) = window.request_inner_size(wanted)
        {
            // Applied at once: no `Resized` event may follow.
            video.resize(got.width, got.height);
        }
    }
}

fn map_key(ev: &KeyEvent) -> Option<PlayerEvent> {
    #[cfg(oxideplay_egui)]
    if let Key::Character(text) = &ev.logical_key {
        match text.as_str() {
            "c" | "C" => return Some(PlayerEvent::ToggleSubtitles),
            "g" | "G" => return Some(PlayerEvent::SubtitleDelay(Some(-100))),
            "h" | "H" => return Some(PlayerEvent::SubtitleDelay(Some(100))),
            "r" | "R" => return Some(PlayerEvent::SubtitleDelay(None)),
            _ => {}
        }
    }
    if is_logical_char(ev, 'q') {
        return Some(PlayerEvent::Quit);
    }
    if is_logical_char(ev, '*') {
        return Some(PlayerEvent::VolumeDelta(5));
    }
    if is_logical_char(ev, '/') {
        return Some(PlayerEvent::VolumeDelta(-5));
    }
    if let Key::Named(named) = &ev.logical_key {
        match named {
            NamedKey::Escape => return Some(PlayerEvent::Quit),
            NamedKey::Space => return Some(PlayerEvent::TogglePause),
            NamedKey::ArrowLeft => {
                return Some(PlayerEvent::SeekRelative(
                    Duration::from_secs(10),
                    SeekDir::Back,
                ));
            }
            NamedKey::ArrowRight => {
                return Some(PlayerEvent::SeekRelative(
                    Duration::from_secs(10),
                    SeekDir::Forward,
                ));
            }
            NamedKey::ArrowUp => {
                return Some(PlayerEvent::SeekRelative(
                    Duration::from_secs(60),
                    SeekDir::Forward,
                ));
            }
            NamedKey::ArrowDown => {
                return Some(PlayerEvent::SeekRelative(
                    Duration::from_secs(60),
                    SeekDir::Back,
                ));
            }
            NamedKey::PageUp => {
                return Some(PlayerEvent::SeekRelative(
                    Duration::from_secs(600),
                    SeekDir::Forward,
                ));
            }
            NamedKey::PageDown => {
                return Some(PlayerEvent::SeekRelative(
                    Duration::from_secs(600),
                    SeekDir::Back,
                ));
            }
            _ => {}
        }
    }

    let code = match ev.physical_key {
        PhysicalKey::Code(c) => c,
        _ => return None,
    };
    match code {
        KeyCode::Escape => Some(PlayerEvent::Quit),
        KeyCode::Space => Some(PlayerEvent::TogglePause),
        KeyCode::ArrowLeft => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(10),
            SeekDir::Back,
        )),
        KeyCode::ArrowRight => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(10),
            SeekDir::Forward,
        )),
        KeyCode::ArrowUp => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(60),
            SeekDir::Forward,
        )),
        KeyCode::ArrowDown => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(60),
            SeekDir::Back,
        )),
        KeyCode::PageUp => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(600),
            SeekDir::Forward,
        )),
        KeyCode::PageDown => Some(PlayerEvent::SeekRelative(
            Duration::from_secs(600),
            SeekDir::Back,
        )),
        KeyCode::NumpadMultiply => Some(PlayerEvent::VolumeDelta(5)),
        KeyCode::NumpadDivide => Some(PlayerEvent::VolumeDelta(-5)),
        _ => None,
    }
}

fn is_logical_char(ev: &KeyEvent, expected: char) -> bool {
    let Key::Character(s) = &ev.logical_key else {
        return false;
    };
    s.chars()
        .next()
        .is_some_and(|c| c.eq_ignore_ascii_case(&expected))
}

impl VideoEngine for WinitVideoEngine {
    fn present(&mut self, frame: &VideoFrame) -> Result<()> {
        if let Some(v) = self.app.video.as_mut() {
            v.render(frame)?;
            self.app.presented = true;
        }
        Ok(())
    }

    fn accepted_surfaces(&self) -> Vec<SurfaceKind> {
        self.app
            .video
            .as_ref()
            .map(|v| v.accepted_surfaces())
            .unwrap_or_default()
    }

    fn present_surface(&mut self, surface: &SurfaceFrame) -> Result<Option<Shown>> {
        let Some(v) = self.app.video.as_mut() else {
            return Ok(None);
        };
        let shown = v.render_surface(surface)?;
        self.app.presented |= shown.is_some();
        Ok(shown)
    }

    fn poll_events(&mut self) -> Vec<PlayerEvent> {
        let Some(event_loop) = self.event_loop.as_mut() else {
            return Vec::new();
        };
        match event_loop.pump_app_events(Some(Duration::ZERO), &mut self.app) {
            PumpStatus::Continue => {}
            PumpStatus::Exit(_) => {
                self.app.quit = true;
                self.app.pending.push(PlayerEvent::Quit);
            }
        }
        let mut events = std::mem::take(&mut self.app.pending);
        // Drain UI-emitted events (button clicks, slider changes).
        #[cfg(oxideplay_egui)]
        if let Some(v) = self.app.video.as_mut() {
            events.extend(v.overlay_take_events());
        }
        events
    }

    fn set_overlay_state(&mut self, state: OverlayState) {
        #[cfg(oxideplay_egui)]
        {
            let paused = !state.playing;
            if let Some(v) = self.app.video.as_mut() {
                // Cue boundaries can fall between two frames of a slide show.
                let subtitle_changed = v.set_overlay_state(state);
                // When paused, the engine doesn't call present_video,
                // so the overlay would never repaint and the user
                // couldn't interact with controls. Redraw the last
                // picture with the overlay here every tick so the
                // controls stay live.
                if paused || subtitle_changed {
                    let _ = v.redraw();
                }
            }
        }
        #[cfg(not(oxideplay_egui))]
        let _ = state;
    }

    fn info(&self) -> String {
        // If the resumed() pump in `new()` had a chance to fire, we
        // know the real GPU adapter + surface; otherwise we fall
        // back to the requested content dims.
        match self.app.video.as_ref() {
            Some(v) => format!("winit+wgpu  {}", v.adapter_summary()),
            None => match self.requested_dims {
                Some((w, h)) => format!("winit+wgpu  requested: {w}x{h} (renderer not up yet)"),
                None => "winit+wgpu  (no dims, renderer not up yet)".into(),
            },
        }
    }

    fn set_source_video_params(&mut self, params: &CodecParameters) {
        // Forward to the renderer if it's already up, otherwise
        // stash the params so `resumed()` can apply them when the
        // wgpu side comes online.
        if let Some(v) = self.app.video.as_mut() {
            v.set_source_video_params(params);
        }
        self.app.follow_display_size();
        self.app.pending_video_params = Some(params.clone());
    }
}
