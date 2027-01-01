//! Output-driver abstraction.
//!
//! An `OutputDriver` is the thing that actually puts decoded audio + video
//! on the user's speakers / screen. The player core pushes frames to it,
//! polls events from it, and asks it what the current master-clock position
//! is (which is usually driven by the audio output rate).

use oxideav_core::{
    AudioFrame, ChannelLayout, CodecParameters, Result, SurfaceFrame, SurfaceKind, VideoFrame,
};
use std::time::Duration;

/// How a surface picture got to the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    /// Drawn from the decoder's own buffer.
    #[cfg_attr(not(all(oxideplay_winit, target_os = "macos")), allow(dead_code))]
    InPlace,
    /// Read back into memory first.
    Copied,
}

/// Snapshot of player state passed to the on-screen overlay each
/// frame. Plain data — no references back to the engine — so the
/// overlay can be swapped between drivers without rewiring lifetimes.
///
/// Wired up by the winit driver (egui paints on top of the wgpu
/// surface). The SDL2 driver ignores it; its default `set_overlay_state`
/// is a no-op. Without the `egui` feature compiled in nothing reads
/// these fields — silenced rather than gated to keep the trait surface
/// uniform across feature combinations.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct OverlayState {
    pub playing: bool,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub volume: f32,
    pub muted: bool,
    pub video_size: Option<(u32, u32)>,
    pub codec_name: Option<String>,
    #[cfg(oxideplay_egui)]
    pub subtitle: Option<std::sync::Arc<str>>,
    #[cfg(oxideplay_egui)]
    pub captions_enabled: Option<bool>,
    #[cfg(oxideplay_egui)]
    pub subtitle_delay_feedback: Option<i64>,
    /// The overlay disables the seek bar after a failed seek.
    pub seekable: bool,
}

/// A user action emitted by the TUI, the window, or any other input surface.
///
/// The player merges these into a single event queue. `f32` payloads
/// (volume) deliberately drop the `Eq` derive that the original enum
/// carried — `Eq` on floats is a footgun and no consumer needs it.
///
/// `SeekAbsolute` / `SetVolume` / `ToggleMute` are only emitted by the
/// egui overlay (winit driver, `egui` feature). They're declared
/// unconditionally so `apply_event` stays exhaustive across feature
/// combos — `#[allow(dead_code)]` keeps -D warnings clean when those
/// variants are unused.
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)]
pub enum PlayerEvent {
    /// Quit the player.
    Quit,
    /// Toggle paused / playing.
    TogglePause,
    /// Seek forward or backward by a duration.
    SeekRelative(Duration, SeekDir),
    /// Nudge the volume up or down (percentage points, -100..=100).
    VolumeDelta(i32),
    /// Seek to an absolute timestamp from the start of the file. Used
    /// by the egui overlay's seek bar — the existing `SeekRelative`
    /// can't express "go to 47% of the timeline" cleanly when the
    /// user drags the thumb across multiple frames.
    SeekAbsolute(Duration),
    /// Set the output volume to an absolute value in `[0.0, 1.0]`.
    /// Emitted by the overlay's volume slider.
    SetVolume(f32),
    /// Toggle muted state (overlay's speaker icon).
    ToggleMute,
    #[cfg(oxideplay_egui)]
    ToggleSubtitles,
    /// Millisecond delta, or `None` to restore the initial offset.
    #[cfg(oxideplay_egui)]
    SubtitleDelay(Option<i64>),
}

/// Direction for relative seeks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekDir {
    Forward,
    Back,
}

/// Abstraction over "the thing that draws frames + plays samples".
///
/// For the SDL2 implementation, both audio and video live in the same
/// driver. A future ALSA-only or wgpu driver could implement this trait
/// too without the player caring.
pub trait OutputDriver {
    /// Present one decoded video frame. A headless/audio-only driver
    /// should simply discard the frame.
    fn present_video(&mut self, frame: &VideoFrame) -> Result<()>;

    /// The kinds of surface picture [`present_surface`](Self::present_surface)
    /// draws from the decoder's own buffer, in order of preference. None
    /// by default: every picture then reaches the driver in memory.
    fn accepted_surfaces(&self) -> Vec<SurfaceKind> {
        Vec::new()
    }

    /// Present a decoded picture that is still in the decoder's buffer.
    /// `None` when nothing was shown (the window is hidden). The default
    /// reads the picture back and presents the copy, so a driver that
    /// never asked for surfaces shows them all the same.
    fn present_surface(&mut self, surface: &SurfaceFrame) -> Result<Option<Shown>> {
        self.present_video(&surface.to_video_frame()?)?;
        Ok(Some(Shown::Copied))
    }

    /// Queue a decoded audio frame for playback. The driver is expected
    /// to own its audio callback and consume this buffer as samples are
    /// needed by the output device.
    fn queue_audio(&mut self, frame: &AudioFrame) -> Result<()>;

    /// Poll any user-input events (window keys, gamepad buttons, etc.).
    fn poll_events(&mut self) -> Vec<PlayerEvent>;

    /// Current position of the master clock. Implementations should use the
    /// audio clock when available; otherwise a wall-clock-based monotonic
    /// counter is acceptable.
    fn master_clock_pos(&self) -> Duration;

    /// Pause / resume both audio and video output.
    fn set_paused(&mut self, paused: bool);

    /// Set the output volume (0.0 = mute, 1.0 = unity gain).
    fn set_volume(&mut self, vol: f32);

    /// Approximate number of samples currently buffered in the audio queue.
    /// The player uses this to throttle decoding so we don't run ahead of
    /// the output and starve memory.
    fn audio_queue_len_samples(&self) -> u64 {
        0
    }

    /// Remaining samples the audio backend can accept before it starts
    /// dropping. See `AudioEngine::audio_headroom_samples`.
    fn audio_headroom_samples(&self) -> u64 {
        u64::MAX
    }

    /// Drop the audio queued but not played yet. Called when a seek
    /// lands: what is still in the queue belongs to the old position,
    /// and playing it out would delay everything after it for good.
    fn flush_audio(&mut self) {}

    /// No more audio is coming for now: start playing what is queued
    /// even if it is less than the backend likes to buffer first.
    fn finish_audio_preroll(&mut self) {}

    /// Time from a sample leaving the queue to it being heard.
    fn audio_latency(&self) -> Duration {
        Duration::ZERO
    }

    /// Per-engine one-liner descriptions for the startup banner —
    /// `(video, audio)`. `None` on either side means that engine is
    /// disabled (e.g. `--vo null`). Default returns `(None, None)`;
    /// `Composite` overrides to surface the real engines' `info()`.
    fn engine_info(&self) -> (Option<String>, Option<String>) {
        (None, None)
    }

    /// Push the latest player state to the driver so its overlay UI
    /// (egui inside the winit driver) can re-render on the next
    /// present. Called every engine tick. Drivers without an overlay
    /// just no-op.
    fn set_overlay_state(&mut self, _state: OverlayState) {}

    /// Tell the driver the source's authoritative speaker layout (from
    /// `CodecParameters::resolved_layout`). Audio backends that do
    /// surround-aware downmix consult this once at stream open;
    /// drivers without an audio path no-op. Default impl is a no-op
    /// so existing OutputDriver impls compile unchanged.
    fn set_source_layout(&mut self, _layout: Option<ChannelLayout>) {}

    /// Push the source's stream-level audio shape (sample format /
    /// rate / channel count / layout, etc.) into the driver once at
    /// stream open. Audio backends used to read these off each
    /// `AudioFrame`; the slim moved them onto `CodecParameters`. Most
    /// drivers no-op; the SDL2 / sysaudio backends cache the format +
    /// channel count so per-frame conversion knows how to interpret
    /// the raw plane bytes.
    fn set_source_audio_params(&mut self, _params: &CodecParameters) {}

    /// Push the source's stream-level video shape (pixel format /
    /// width / height / time_base) into the driver once at stream
    /// open. Video backends used to read these off each `VideoFrame`;
    /// the slim moved them onto `CodecParameters`. Default no-op so
    /// audio-only drivers compile unchanged.
    fn set_source_video_params(&mut self, _params: &CodecParameters) {}

    /// True for video engines with no real-time deadline (e.g.
    /// `--vo hash`). When true, the player's main loop bypasses A/V
    /// pacing + `trim_video_queue` and presents every queued frame at
    /// max throughput — required to make the hash digest deterministic
    /// across runs (otherwise tick-to-tick jitter changes which frames
    /// get dropped). Default false: real renderers want pts-paced
    /// presentation.
    fn video_drains_immediately(&self) -> bool {
        false
    }

    /// The same for audio (`--ao hash`): it takes the decoder's frames
    /// as they are, nobody listens to their timing.
    fn audio_drains_immediately(&self) -> bool {
        false
    }
}

/// Blanket impl so `Box<dyn OutputDriver>` can stand in for a concrete
/// `D: OutputDriver` everywhere the player is generic. This lets `main`
/// pick between SDL2 and winit at runtime by building different
/// boxed drivers and passing them into the same `Player<Box<dyn _>>`.
impl<D: OutputDriver + ?Sized> OutputDriver for Box<D> {
    fn present_video(&mut self, frame: &VideoFrame) -> Result<()> {
        (**self).present_video(frame)
    }
    fn accepted_surfaces(&self) -> Vec<SurfaceKind> {
        (**self).accepted_surfaces()
    }
    fn present_surface(&mut self, surface: &SurfaceFrame) -> Result<Option<Shown>> {
        (**self).present_surface(surface)
    }
    fn queue_audio(&mut self, frame: &AudioFrame) -> Result<()> {
        (**self).queue_audio(frame)
    }
    fn poll_events(&mut self) -> Vec<PlayerEvent> {
        (**self).poll_events()
    }
    fn master_clock_pos(&self) -> Duration {
        (**self).master_clock_pos()
    }
    fn set_paused(&mut self, paused: bool) {
        (**self).set_paused(paused)
    }
    fn set_volume(&mut self, vol: f32) {
        (**self).set_volume(vol)
    }
    fn audio_queue_len_samples(&self) -> u64 {
        (**self).audio_queue_len_samples()
    }
    fn audio_headroom_samples(&self) -> u64 {
        (**self).audio_headroom_samples()
    }
    fn flush_audio(&mut self) {
        (**self).flush_audio()
    }
    fn finish_audio_preroll(&mut self) {
        (**self).finish_audio_preroll()
    }
    fn audio_latency(&self) -> Duration {
        (**self).audio_latency()
    }
    fn engine_info(&self) -> (Option<String>, Option<String>) {
        (**self).engine_info()
    }
    fn set_overlay_state(&mut self, state: OverlayState) {
        (**self).set_overlay_state(state)
    }
    fn set_source_layout(&mut self, layout: Option<ChannelLayout>) {
        (**self).set_source_layout(layout)
    }
    fn set_source_audio_params(&mut self, params: &CodecParameters) {
        (**self).set_source_audio_params(params)
    }
    fn set_source_video_params(&mut self, params: &CodecParameters) {
        (**self).set_source_video_params(params)
    }
    fn video_drains_immediately(&self) -> bool {
        (**self).video_drains_immediately()
    }
    fn audio_drains_immediately(&self) -> bool {
        (**self).audio_drains_immediately()
    }
}
