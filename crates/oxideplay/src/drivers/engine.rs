//! Split-responsibility output traits.
//!
//! The old `OutputDriver` trait handled audio *and* video in one object,
//! which forced every driver (SDL2, winit) to own both halves. The
//! `--vo` / `--ao` CLI flags need the opposite: any video engine
//! composed with any audio engine. We split into:
//!
//! - [`VideoEngine`]: presents frames and pumps window-input events.
//! - [`AudioEngine`]: consumes audio frames and owns the master clock.
//!
//! A [`Composite`] struct carries an `Option<Box<dyn VideoEngine>>` and
//! an `Option<Box<dyn AudioEngine>>`, and implements the player's
//! original [`OutputDriver`] trait on top of them. That way the player
//! core (and every call-site that already speaks `OutputDriver`) keeps
//! working unchanged — the composition happens at `build_driver` time.

use std::time::Duration;

use oxideav_core::{
    AudioFrame, ChannelLayout, CodecParameters, Result, SurfaceFrame, SurfaceKind, VideoFrame,
};

use crate::driver::{OutputDriver, OverlayState, PlayerEvent, Shown};

/// Per-frame video presentation + window-input pump. Implementations:
/// `SdlVideoEngine`, `WinitVideoEngine`, `NullVideoEngine` (used when
/// `--vo none`).
pub trait VideoEngine: Send {
    fn present(&mut self, frame: &VideoFrame) -> Result<()>;
    /// The kinds of surface picture this engine draws from the decoder's
    /// own buffer ([`present_surface`](Self::present_surface)). None by
    /// default; only an engine that can bind such a buffer lists any.
    fn accepted_surfaces(&self) -> Vec<SurfaceKind> {
        Vec::new()
    }
    /// Present a picture that is still in the decoder's buffer; `None`
    /// when nothing was shown. The default reads it back and presents
    /// the copy.
    fn present_surface(&mut self, surface: &SurfaceFrame) -> Result<Option<Shown>> {
        self.present(&surface.to_video_frame()?)?;
        Ok(Some(Shown::Copied))
    }
    /// Drain any queued user-input events (keyboard, close button).
    /// Audio-only engines return an empty Vec.
    fn poll_events(&mut self) -> Vec<PlayerEvent> {
        Vec::new()
    }
    /// The video path gets a chance to react to pause, e.g. by
    /// pausing a GPU render timer. Most just don't care.
    fn set_paused(&mut self, _paused: bool) {}
    /// One-line human-readable description — driver name, GPU / render
    /// backend, initial surface size, pixel format, etc. Printed by
    /// `oxideplay` at startup so users can confirm they got the
    /// backend they expected.
    fn info(&self) -> String {
        "unknown".into()
    }
    /// Push the latest player state for the on-screen overlay UI to
    /// render. Called every engine tick. Default is a no-op — only
    /// the winit (egui) engine implements it.
    fn set_overlay_state(&mut self, _state: OverlayState) {}

    /// Tell the video engine the source's stream-level shape (pixel
    /// format + width + height + time_base) once at stream open.
    /// Engines used to read these off each `VideoFrame`; the slim
    /// moved them onto `CodecParameters` so the engine pulls them
    /// from there and pushes them in here. Default no-op so engines
    /// without a video path compile unchanged.
    fn set_source_video_params(&mut self, _params: &CodecParameters) {}

    /// True for engines that have no real-time deadline (e.g.
    /// `--vo hash`). The player's main loop skips A/V pacing +
    /// stale-frame trim when this is true, so every decoded frame
    /// is presented in order at max throughput. Default false:
    /// real renderers want pts-paced presentation.
    fn drains_immediately(&self) -> bool {
        false
    }
}

/// Audio output + master-clock owner. Implementations: `SdlAudioEngine`,
/// `SysAudioEngine`, `NullAudioEngine` (used when `--ao none`).
pub trait AudioEngine: Send {
    fn queue(&mut self, frame: &AudioFrame) -> Result<()>;

    /// Current position of the master clock — typically
    /// `samples_played / sample_rate`.
    fn master_clock_pos(&self) -> Duration;

    fn set_paused(&mut self, paused: bool);
    fn set_volume(&mut self, vol: f32);

    /// Approximate samples still queued to the device. Used by the
    /// player to throttle the decoder.
    fn audio_queue_len_samples(&self) -> u64 {
        0
    }
    /// How many samples (per channel) can still be queued before the
    /// backend starts dropping. `u64::MAX` means "no soft cap" (engines
    /// that block or grow on demand). The player consults this as its
    /// audio-side back-pressure signal: if the headroom drops below a
    /// threshold, it stops pulling new audio frames from the decode
    /// worker and lets the downstream channels fill, which eventually
    /// blocks the decoder and then the demuxer.
    fn audio_headroom_samples(&self) -> u64 {
        u64::MAX
    }
    /// Drop what is queued but not played yet (a seek landed). Default
    /// no-op, for engines that keep no queue.
    fn flush(&mut self) {}
    /// Play whatever is queued without waiting for more — the stream is
    /// over, or shorter than the engine's start-up buffer.
    fn finish_preroll(&mut self) {}
    /// Output-side latency reported by the backend, if available: how
    /// long after `master_clock_pos` has counted a sample it is heard.
    /// See `oxideav_sysaudio::Stream::latency` — the player holds the
    /// pictures back by it, which matters most over Bluetooth / network
    /// sinks.
    fn latency(&self) -> Option<Duration> {
        None
    }
    /// True for engines that take the decoder's frames as they are, with
    /// no regard to when they would be heard (`--ao hash`).
    fn drains_immediately(&self) -> bool {
        false
    }
    /// One-line human-readable description — driver name, device
    /// sample rate / channels / format, and a note on how the
    /// backend measures `latency()` (end-to-end vs. driver-queue vs.
    /// software-estimate). Printed by `oxideplay` at startup.
    fn info(&self) -> String {
        "unknown".into()
    }
    /// Tell the engine the *source*'s authoritative speaker layout (as
    /// surfaced by `CodecParameters::resolved_layout`). Audio engines
    /// that do surround-aware downmix (sysaudio) consult this to pick
    /// the right matrix; the SDL2 / null engines no-op. Default impl
    /// is a no-op so existing engines compile unchanged.
    fn set_source_layout(&mut self, _layout: Option<ChannelLayout>) {}

    /// Tell the engine the source's stream-level audio shape (sample
    /// format + sample rate + channel count + layout) once at stream
    /// open. Engines used to read these off each `AudioFrame`; the
    /// slim moved them onto `CodecParameters` so the engine pulls
    /// them from there and pushes them in here. Default no-op so
    /// engines without an audio path (or that only need
    /// `set_source_layout`) compile unchanged.
    fn set_source_audio_params(&mut self, _params: &CodecParameters) {}
}

/// Combines an optional video engine with an optional audio engine into
/// the player's original [`OutputDriver`] trait. `--vo none` → `None`
/// for the video slot (present is a no-op, poll_events returns empty);
/// `--ao none` → `None` for audio (clock ticks from a wall-clock
/// fallback).
pub struct Composite {
    pub video: Option<Box<dyn VideoEngine>>,
    pub audio: Option<Box<dyn AudioEngine>>,
    /// Fallback wall-clock start used when `audio` is None. Set to
    /// `None` while paused so elapsed doesn't keep accumulating.
    wall_start: Option<std::time::Instant>,
    wall_accum: Duration,
}

impl Composite {
    pub fn new(video: Option<Box<dyn VideoEngine>>, audio: Option<Box<dyn AudioEngine>>) -> Self {
        Self {
            video,
            audio,
            wall_start: Some(std::time::Instant::now()),
            wall_accum: Duration::ZERO,
        }
    }
}

impl OutputDriver for Composite {
    fn present_video(&mut self, frame: &VideoFrame) -> Result<()> {
        match self.video.as_mut() {
            Some(v) => v.present(frame),
            None => Ok(()),
        }
    }

    fn accepted_surfaces(&self) -> Vec<SurfaceKind> {
        self.video
            .as_ref()
            .map(|v| v.accepted_surfaces())
            .unwrap_or_default()
    }

    fn present_surface(&mut self, surface: &SurfaceFrame) -> Result<Option<Shown>> {
        match self.video.as_mut() {
            Some(v) => v.present_surface(surface),
            None => Ok(None),
        }
    }

    fn queue_audio(&mut self, frame: &AudioFrame) -> Result<()> {
        match self.audio.as_mut() {
            Some(a) => a.queue(frame),
            None => Ok(()),
        }
    }

    fn poll_events(&mut self) -> Vec<PlayerEvent> {
        match self.video.as_mut() {
            Some(v) => v.poll_events(),
            None => Vec::new(),
        }
    }

    fn master_clock_pos(&self) -> Duration {
        if let Some(a) = self.audio.as_ref() {
            return a.master_clock_pos();
        }
        // No audio output → walk wall-clock time. Accurate enough for
        // video-only playback; the decoder pacing doesn't need sample
        // precision.
        match self.wall_start {
            Some(t) => self.wall_accum + t.elapsed(),
            None => self.wall_accum,
        }
    }

    fn set_paused(&mut self, paused: bool) {
        if let Some(a) = self.audio.as_mut() {
            a.set_paused(paused);
        }
        if let Some(v) = self.video.as_mut() {
            v.set_paused(paused);
        }
        // Freeze / unfreeze the wall-clock fallback regardless of
        // whether the audio engine exists — it's only consulted when
        // audio is absent but should behave consistently.
        if paused {
            if let Some(t) = self.wall_start.take() {
                self.wall_accum += t.elapsed();
            }
        } else if self.wall_start.is_none() {
            self.wall_start = Some(std::time::Instant::now());
        }
    }

    fn set_volume(&mut self, vol: f32) {
        if let Some(a) = self.audio.as_mut() {
            a.set_volume(vol);
        }
    }

    fn audio_queue_len_samples(&self) -> u64 {
        self.audio
            .as_ref()
            .map(|a| a.audio_queue_len_samples())
            .unwrap_or(0)
    }

    fn audio_headroom_samples(&self) -> u64 {
        self.audio
            .as_ref()
            .map(|a| a.audio_headroom_samples())
            .unwrap_or(u64::MAX)
    }

    fn flush_audio(&mut self) {
        if let Some(a) = self.audio.as_mut() {
            a.flush();
        }
    }

    fn finish_audio_preroll(&mut self) {
        if let Some(a) = self.audio.as_mut() {
            a.finish_preroll();
        }
    }

    fn audio_latency(&self) -> Duration {
        self.audio
            .as_ref()
            .and_then(|a| a.latency())
            .unwrap_or_default()
    }

    fn engine_info(&self) -> (Option<String>, Option<String>) {
        (
            self.video.as_ref().map(|v| v.info()),
            self.audio.as_ref().map(|a| a.info()),
        )
    }

    fn set_overlay_state(&mut self, state: OverlayState) {
        if let Some(v) = self.video.as_mut() {
            v.set_overlay_state(state);
        }
    }

    fn set_source_layout(&mut self, layout: Option<ChannelLayout>) {
        if let Some(a) = self.audio.as_mut() {
            a.set_source_layout(layout);
        }
    }

    fn set_source_audio_params(&mut self, params: &CodecParameters) {
        if let Some(a) = self.audio.as_mut() {
            a.set_source_audio_params(params);
        }
    }

    fn set_source_video_params(&mut self, params: &CodecParameters) {
        if let Some(v) = self.video.as_mut() {
            v.set_source_video_params(params);
        }
    }

    fn video_drains_immediately(&self) -> bool {
        self.video
            .as_ref()
            .map(|v| v.drains_immediately())
            .unwrap_or(false)
    }

    fn audio_drains_immediately(&self) -> bool {
        self.audio.as_ref().is_some_and(|a| a.drains_immediately())
    }
}

// `--vo none` and `--ao none` are handled by passing `None` for the
// respective slot in `Composite`; no stub engine needed.
