//! SDL2 audio output engine. Uses the queue API
//! (`SDL_QueueAudio` + `SDL_GetQueuedAudioSize`) rather than
//! callbacks, so no Rust closure has to cross the FFI boundary. The
//! master clock comes from `(total_queued - currently_queued) /
//! bytes_per_second`.
//!
//! SDL2 is loaded + ref-counted through
//! [`crate::drivers::sdl2_root`]; video lives in a separate engine.

use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use oxideav_core::{AudioFrame, ChannelLayout, CodecParameters, Error, Result, SampleFormat};

use crate::drivers::audio_convert::LinearResampler;
use crate::drivers::audio_routing::{AudioRouter, DownmixPolicy, HeadphoneStatus, decide_routing};
use crate::drivers::engine::AudioEngine;
use crate::drivers::sdl2_loader::{self as ldr, SDL_AudioDeviceID, SDL_AudioSpec, Sdl2Lib};
use crate::drivers::sdl2_root::{self, SubsystemGuard};

pub struct SdlAudioEngine {
    lib: Arc<Sdl2Lib>,
    _guard: SubsystemGuard,
    dev: SDL_AudioDeviceID,
    /// Output sample rate (what SDL negotiated with the device).
    sample_rate: u32,
    /// Bytes per output sample frame (channels * sizeof(f32) = ch * 4).
    bytes_per_frame: u32,
    output_channels: u16,
    policy: DownmixPolicy,
    layout: Option<ChannelLayout>,
    /// The buffer SDL hands to the device in one go.
    buffer: Duration,
    /// Total bytes ever pushed to SDL via `SDL_QueueAudio`.
    total_queued_bytes: u64,
    volume: f32,
    paused: bool,
    /// Source-side audio shape, cached from
    /// [`AudioEngine::set_source_audio_params`]. Used to interpret the
    /// raw bytes inside each `AudioFrame` (which no longer carries
    /// these fields). Defaults are placeholders — overwritten before
    /// the first frame arrives.
    src_format: SampleFormat,
    src_channels: u16,
    src_sample_rate: u32,
    router: AudioRouter,
    resampler: LinearResampler,
}

unsafe impl Send for SdlAudioEngine {}

impl SdlAudioEngine {
    pub fn new(sample_rate: u32, src_channels: u16, policy: DownmixPolicy) -> Result<Self> {
        let channels = policy.device_channels(src_channels, 2)?;
        let guard = sdl2_root::acquire(sdl2_root::AUDIO_MASK)?;
        let lib = guard.lib().clone();
        let bytes_per_frame = (channels as u32) * 4;
        let desired = SDL_AudioSpec {
            freq: sample_rate as c_int,
            format: ldr::AUDIO_F32,
            channels: channels as u8,
            silence: 0,
            samples: 1024,
            padding: 0,
            size: 0,
            // Queue API — no callback.
            callback: None,
            userdata: ptr::null_mut(),
        };
        let mut obtained: SDL_AudioSpec = SDL_AudioSpec {
            freq: 0,
            format: 0,
            channels: 0,
            silence: 0,
            samples: 0,
            padding: 0,
            size: 0,
            callback: None,
            userdata: ptr::null_mut(),
        };
        let dev = unsafe {
            (lib.SDL_OpenAudioDevice)(
                ptr::null(),
                0,
                &desired as *const _,
                &mut obtained as *mut _,
                0,
            )
        };
        if dev == 0 {
            return Err(Error::other(format!(
                "SDL_OpenAudioDevice failed: {}",
                lib.last_error()
            )));
        }
        // Start the device immediately — it outputs silence until the
        // main thread feeds it samples, which keeps the open/close
        // cycle cheap.
        unsafe { (lib.SDL_PauseAudioDevice)(dev, 0) };
        Ok(Self {
            lib,
            _guard: guard,
            dev,
            sample_rate,
            bytes_per_frame,
            output_channels: channels,
            policy,
            layout: None,
            buffer: Duration::from_secs_f64(
                f64::from(obtained.samples) / f64::from(sample_rate.max(1)),
            ),
            total_queued_bytes: 0,
            volume: 1.0,
            paused: false,
            src_format: SampleFormat::F32,
            src_channels,
            src_sample_rate: sample_rate,
            router: AudioRouter::default(),
            resampler: LinearResampler::default(),
        })
    }
}

impl Drop for SdlAudioEngine {
    fn drop(&mut self) {
        if self.dev != 0 {
            unsafe { (self.lib.SDL_CloseAudioDevice)(self.dev) };
        }
    }
}

impl AudioEngine for SdlAudioEngine {
    fn queue(&mut self, frame: &AudioFrame) -> Result<()> {
        if frame.samples == 0 {
            return Ok(());
        }
        self.policy
            .check_channels(self.src_channels, self.output_channels)?;
        let layout = self
            .layout
            .filter(|l| l.channel_count() == self.src_channels)
            .unwrap_or_else(|| ChannelLayout::from_count(self.src_channels));
        let routing = decide_routing(
            layout,
            self.output_channels,
            HeadphoneStatus::Unknown,
            self.policy,
        );
        let buf = self
            .router
            .route(frame, self.src_format, self.src_channels, layout, routing);
        let final_buf = self.resampler.process(
            buf,
            self.src_sample_rate,
            self.sample_rate,
            self.output_channels as usize,
        );
        if final_buf.is_empty() {
            return Ok(());
        }
        // Apply volume in-place — queue API has no callback, so this
        // is the only hook we get.
        let vol = self.volume;
        if (vol - 1.0).abs() > f32::EPSILON {
            for s in final_buf.iter_mut() {
                *s *= vol;
            }
        }
        let byte_len = std::mem::size_of_val(final_buf) as u32;
        let rc = unsafe {
            (self.lib.SDL_QueueAudio)(self.dev, final_buf.as_ptr() as *const c_void, byte_len)
        };
        if rc != 0 {
            return Err(Error::other(format!(
                "SDL_QueueAudio failed: {}",
                self.lib.last_error()
            )));
        }
        self.total_queued_bytes += byte_len as u64;
        Ok(())
    }

    fn master_clock_pos(&self) -> Duration {
        let queued = unsafe { (self.lib.SDL_GetQueuedAudioSize)(self.dev) } as u64;
        let bpf = self.bytes_per_frame.max(1) as u64;
        let played_frames = self.total_queued_bytes.saturating_sub(queued) / bpf;
        let sr = self.sample_rate.max(1) as u64;
        let secs = played_frames / sr;
        let frac = played_frames % sr;
        let nanos = (frac * 1_000_000_000) / sr;
        Duration::new(secs, nanos as u32)
    }

    fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        unsafe {
            (self.lib.SDL_PauseAudioDevice)(self.dev, if paused { 1 } else { 0 });
        }
    }

    fn set_volume(&mut self, vol: f32) {
        self.volume = vol.clamp(0.0, 1.0);
    }

    fn audio_queue_len_samples(&self) -> u64 {
        let queued_bytes = unsafe { (self.lib.SDL_GetQueuedAudioSize)(self.dev) } as u64;
        let bpf = self.bytes_per_frame.max(1) as u64;
        queued_bytes / bpf
    }

    fn audio_headroom_samples(&self) -> u64 {
        // SDL2's queue has no hard cap — it'll grow unbounded if we
        // keep pushing. Impose a ~4s soft target so the player
        // applies back-pressure the same way it does against
        // oxideav-sysaudio.
        let target = self.sample_rate as u64 * 4;
        target.saturating_sub(self.audio_queue_len_samples())
    }

    fn flush(&mut self) {
        self.resampler.reset();
        // Take the dropped bytes out of the total too, so the clock —
        // queued minus pending — does not jump over them.
        unsafe {
            let pending = (self.lib.SDL_GetQueuedAudioSize)(self.dev);
            (self.lib.SDL_ClearQueuedAudio)(self.dev);
            self.total_queued_bytes = self.total_queued_bytes.saturating_sub(u64::from(pending));
        }
    }

    fn latency(&self) -> Option<Duration> {
        // SDL says nothing about the device. What is known is that a
        // buffer leaves the queue as a whole when the one before it
        // starts playing: at least that much is still to be heard.
        Some(self.buffer)
    }

    fn info(&self) -> String {
        // Flag the partial latency clearly so users don't confuse it
        // with e.g. PulseAudio's server-reported one.
        format!(
            "sdl2 @ {} Hz {}ch f32 — latency: {} ms (SDL's own buffer only)",
            self.sample_rate,
            self.output_channels,
            self.buffer.as_millis()
        )
    }

    fn set_source_layout(&mut self, layout: Option<ChannelLayout>) {
        self.layout = layout;
    }

    fn set_source_audio_params(&mut self, params: &CodecParameters) {
        self.layout = params.resolved_layout();
        if let Some(f) = params.sample_format {
            self.src_format = f;
        }
        if let Some(c) = params.resolved_channels()
            && c > 0
        {
            self.src_channels = c;
        }
        if let Some(r) = params.sample_rate
            && r > 0
        {
            self.src_sample_rate = r;
        }
    }
}
