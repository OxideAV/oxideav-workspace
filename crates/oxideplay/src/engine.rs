//! Main-thread playback engine.
//!
//! Replaces the legacy `Player<D>` + `run_loop` pair: the
//! [`PlayerEngine`] consumes [`EngineMsg`]s produced by a
//! [`crate::job_sink::ChannelSink`] running on the executor's
//! mux thread, drives A/V sync, applies the TUI key bindings
//! (pause / seek / volume / quit), and presents frames to the
//! [`crate::driver::OutputDriver`].
//!
//! The master clock counts the samples the device has played, less its
//! latency. [`crate::audio_sync`] makes that the stream's own time: each
//! audio frame is queued where its timestamp says, with silence in the
//! holes and without what is there twice.
//!
//! Pause is back-pressure: when paused, the engine stops draining
//! `frames_rx`, the channel fills, the executor's mux loop blocks
//! inside its `SyncSender::send`, the decode workers block in their
//! own sends, and the demuxer ultimately stalls. Resume = drain
//! again. Zero executor-side work needed.
//!
//! Seek goes through the executor's [`oxideav_pipeline::ExecutorHandle`]
//! — the engine calls `seek_with_generation(...)` and discards every
//! `Frame` arriving on `frames_rx` until a matching
//! `Barrier(SeekFlush { gen, landed_pts, time_base })` lands. The audio
//! still queued for the device is dropped there too.
//!
//! The demuxer lands on a key frame, up to a whole GOP before the
//! target, because decoding can only start there. Playback starts at the
//! target all the same: the frames in between are decoded and dropped,
//! audio from the target on waits, and the old picture stays up. Once
//! the picture of the target is there the clock is anchored at the
//! target and everything starts together (see [`Cue`]).

use std::collections::VecDeque;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use oxideav::pipeline::{BarrierKind, ExecutorHandle, FailureStage};
use oxideav_core::{
    AudioFrame, CodecParameters, Error, Frame, MediaType, Result, StreamInfo, SurfaceKind,
};

use crate::audio_sync::{self, DRIFT_TOLERANCE, Fit, FrameClock, START_TOLERANCE};
use crate::driver::{OutputDriver, OverlayState, PlayerEvent, SeekDir, Shown};
use crate::media_controls::{MediaCommand, MediaControls, PlaybackState, TrackInfo};
use crate::surfaces::{Gate, GateKeeper, Picture, VideoPath};
use crate::timings;
use crate::tui;

/// Most decoded video frames the engine's main-thread queue holds
/// (≈ 9.6 s @ 25 fps, ≈ 4 s @ 60 fps). A low cap engages video
/// back-pressure during a routine 1-2 s of decoder lookahead, which
/// also blocks the audio frames muxed behind it on the same channel.
const VIDEO_QUEUE_MAX_FRAMES: usize = 240;

/// Memory the queued pictures may take: 240 frames are 0.7 GB at 1080p
/// but 6 GB of 10-bit 4K, and a hardware decoder fills whatever it is
/// given. 512 MiB is 172 frames of 1080p, 43 of 4K and 21 of 10-bit 4K.
/// A picture left in its decoder's buffer counts with the size of that
/// buffer: holding it costs the decoder as much.
const VIDEO_QUEUE_MAX_BYTES: usize = 512 << 20;

/// Frames always allowed, whatever their size.
const VIDEO_QUEUE_MIN_FRAMES: usize = 8;

/// How stale a decoded video frame can get before we skip it rather
/// than present it. Same constant as the legacy player.
const VIDEO_FRAME_MAX_BEHIND: Duration = Duration::from_millis(100);

/// Audio that may pile up behind a target the video does not reach: its
/// track can be over by then. Playback starts without the picture.
const CUE_AUDIO_MAX: Duration = Duration::from_secs(10);

/// Video decoded this far ahead with no audio to go with it: none is
/// coming for now. Muxers interleave more closely than that.
const VIDEO_LEAD: Duration = Duration::from_secs(2);

/// No audio for the driver in this time: more than a decoder's stutter.
const AUDIO_PAUSE: Duration = Duration::from_millis(100);

/// Longest stretch of silence made in one go.
const SILENCE_STEP: Duration = Duration::from_millis(250);

/// How often the device is asked for its latency, and the change that
/// matters: some backends report it per buffer, and it wobbles.
const LATENCY_INTERVAL: Duration = Duration::from_millis(500);
const LATENCY_STEP: Duration = Duration::from_millis(10);

/// Slack when a timestamp is compared with a seek target, for the
/// rounding both went through.
const PTS_SLACK: Duration = Duration::from_millis(1);

/// Cross-thread message produced by [`crate::job_sink::ChannelSink`]
/// on the executor's mux thread, consumed by [`PlayerEngine::run`]
/// on the main thread.
pub enum EngineMsg {
    /// Sink lifecycle: streams are now known. Always the first
    /// message — the main thread uses this to size the audio /
    /// video output drivers before entering the engine loop.
    Started(Vec<StreamInfo>),
    /// One decoded frame ready for presentation. `kind` identifies
    /// the stream (audio / video / extras emitted by multi-port
    /// filters like spectrogram). Synthesised playback jobs use
    /// `MediaType::Unknown` — the engine dispatches on the `Frame`
    /// variant instead, so `kind` is informational only.
    Frame {
        #[allow(dead_code)]
        kind: MediaType,
        frame: Frame,
    },
    /// A stream changed its shape mid-stream (picture size / pixel
    /// format, sample rate / channels / sample format): `params`
    /// describes every frame of that stream from the next one on. From
    /// the executor's `JobSink::stream_params` hook — the in-band
    /// `Frame::StreamParams` event, never delivered as a `Frame`.
    StreamParams {
        #[allow(dead_code)]
        kind: MediaType,
        params: Box<CodecParameters>,
    },
    /// Flow barrier from the executor (today only `SeekFlush`).
    /// Engine drops in-flight buffers and re-anchors its clock.
    Barrier(BarrierKind),
    /// The sources are read to their end and every frame of them is
    /// ahead of this message. Only a seek brings more.
    EndReached,
    /// The executor's `finish()` has run; no more messages will
    /// follow.
    Finished,
}

/// Main-thread playback engine. Constructed after the first
/// [`EngineMsg::Started`] is observed (so the driver's audio +
/// video output sizes are already correct), runs until the user
/// quits or the executor reports finished.
pub struct PlayerEngine {
    driver: Box<dyn OutputDriver>,
    exec_handle: ExecutorHandle,
    frames_rx: Receiver<EngineMsg>,

    // ── streams ─────────────────────────────────────────
    audio_stream: Option<StreamInfo>,
    video_stream: Option<StreamInfo>,
    audio_rate: u32,

    // ── A/V sync ────────────────────────────────────────
    /// Decoded video frames pending presentation. Popped in
    /// pts-order as wallclock catches up. A frame that is the first of
    /// a new mid-stream shape carries that shape: the driver is
    /// re-planned when the frame leaves the queue (presented or
    /// dropped), so the frames queued ahead of it are still drawn with
    /// the shape they were decoded with.
    video_queue: VecDeque<QueuedVideo>,
    /// A video shape change announced but not yet attached to a frame
    /// (the next video frame to arrive takes it).
    pending_video_params: Option<CodecParameters>,
    /// The surface kinds the driver draws from the decoder's buffer. A
    /// surface of any other kind is read back as it arrives.
    driver_surfaces: Vec<SurfaceKind>,
    /// The engine's end of the bound on surfaces in `frames_rx`.
    surface_gate: Option<GateKeeper>,
    #[cfg(oxideplay_egui)]
    subtitles: Option<crate::subtitles::Subtitles>,
    /// How the pictures get to the screen, once one has arrived.
    video_path: Option<VideoPath>,
    /// The driver read the last surface it was shown back into memory.
    driver_copies: bool,
    /// Stream time of the first sample queued since the clock was last
    /// anchored.
    clock_origin: Duration,
    /// Driver master-clock samples at that moment.
    clock_baseline_samples: u64,
    /// The position does not go below this: nothing was heard before.
    clock_floor: Duration,
    /// The first timestamp of the file, which the user knows as 0.
    file_start: Duration,
    /// How long after the driver has counted a sample it is heard.
    audio_latency: Duration,
    latency_checked: Option<Instant>,
    /// Set while the video plays on without the audio clock: the audio
    /// track is over, or has a gap longer than the video queue. See
    /// [`Self::keep_clock_moving`].
    free_run: Option<FreeRun>,
    /// Stream time at which the audio handed to the driver ends.
    last_audio_end: Duration,
    /// Tells when each audio frame that arrives starts.
    audio_clock: FrameClock,
    /// How far the next audio frame may be off `last_audio_end`.
    audio_tolerance: Duration,
    /// When the driver was last given any.
    audio_fed: Option<Instant>,
    /// Since when the driver has had nothing left to play.
    audio_dry_since: Option<Instant>,
    /// pts of the most recent video frame pushed into `video_queue`.
    last_video_pts: Option<i64>,
    /// pts of the most recent video frame actually presented.
    last_video_presented_pts: Option<i64>,

    // ── state ───────────────────────────────────────────
    paused: bool,
    volume: f32,
    /// Independent of `volume` — when `muted=true` the driver gets
    /// `set_volume(0.0)` but `volume` keeps the user's choice so
    /// unmute restores it. The egui overlay's mute toggle reads + writes
    /// this through `PlayerEvent::ToggleMute`.
    muted: bool,
    /// Set while playback is about to start, at the head of the file or
    /// at a seek target. The clock stands still meanwhile.
    cue: Option<Cue>,
    /// Audio the driver has not been given yet: everything that arrives
    /// while `cue` is set, then whatever exceeds its room.
    held_audio: VecDeque<HeldAudio>,
    /// Sample rate of the newest audio received; `audio_rate` is the one
    /// of the newest audio handed to the driver.
    held_audio_rate: u32,
    /// Show the next picture although paused: a seek moved it.
    refresh_picture: bool,
    /// Sticky flag — set when the demuxer reports `Unsupported` on
    /// its first seek so subsequent UI seeks no-op silently.
    seek_supported: bool,
    /// True once the executor has reported `EndReached` or `Finished`:
    /// what is queued is all there is, unless a seek lands.
    executor_done: bool,
    /// Whether anything at all came out of each decoder.
    seen_audio: bool,
    seen_video: bool,

    // ── UI ──────────────────────────────────────────────
    tui_guard: Option<tui::TuiGuard>,
    last_status: Instant,
    duration: Option<Duration>,

    // ── system Now Playing widget ───────────────────────
    /// macOS Control-Center / lock-screen / Touch-Bar
    /// integration (no-op on every other platform, and on macOS
    /// when the `media-controls` cargo feature is off OR
    /// MediaPlayer.framework failed to load). The engine pushes
    /// state changes here and polls `take_command` after the
    /// driver's own event queue.
    media_controls: Box<dyn MediaControls>,
    /// One-shot: the engine's first iteration calls
    /// `media_controls.set_track(track)` once the driver is up.
    /// Setting it before then would race the driver init on
    /// macOS.
    track_info: TrackInfo,
    /// Last `PlaybackState` we pushed to the OS widget — used to
    /// suppress redundant `set_playback_state` calls on every
    /// tick (the engine's `paused` flag toggles at user-input
    /// rate, not per tick, but we want to be defensive).
    last_pushed_state: Option<PlaybackState>,
    /// True until the first `set_track` push has gone out.
    media_controls_pending_track: bool,
}

impl PlayerEngine {
    /// Construct the engine. The driver should already match the audio
    /// + video shape declared in `streams` (caller built it after the
    ///   first `EngineMsg::Started` arrived).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mut driver: Box<dyn OutputDriver>,
        exec_handle: ExecutorHandle,
        frames_rx: Receiver<EngineMsg>,
        streams: &[StreamInfo],
        duration: Option<Duration>,
        tui_guard: Option<tui::TuiGuard>,
        media_controls: Box<dyn MediaControls>,
        track_info: TrackInfo,
    ) -> Self {
        let audio_stream = streams
            .iter()
            .find(|s| s.params.media_type == MediaType::Audio)
            .cloned();
        let video_stream = streams
            .iter()
            .find(|s| s.params.media_type == MediaType::Video)
            .cloned();
        let audio_rate = audio_stream
            .as_ref()
            .and_then(|s| s.params.sample_rate)
            .unwrap_or(48_000);

        // Push the source's resolved channel layout into the driver so
        // surround-aware backends pick the right downmix matrix
        // (passthrough / LoRo / Binaural / etc.) before the first
        // frame arrives. `None` triggers the channel-count fallback in
        // the driver itself.
        let src_layout = audio_stream
            .as_ref()
            .and_then(|s| s.params.resolved_layout());
        driver.set_source_layout(src_layout);

        // Push the full per-stream `CodecParameters` so the driver can
        // cache sample format / channel count / pixel format / width /
        // height — those used to live on every Audio/VideoFrame, but
        // the slim moved them onto the stream's `CodecParameters`. The
        // driver consults its cache on each frame instead of reading
        // the (now slim) frame.
        if let Some(s) = audio_stream.as_ref() {
            driver.set_source_audio_params(&s.params);
        }
        if let Some(s) = video_stream.as_ref() {
            driver.set_source_video_params(&s.params);
        }

        let driver_surfaces = driver.accepted_surfaces();

        Self {
            driver,
            exec_handle,
            frames_rx,
            audio_stream,
            video_stream,
            audio_rate,
            video_queue: VecDeque::new(),
            pending_video_params: None,
            driver_surfaces,
            surface_gate: None,
            #[cfg(oxideplay_egui)]
            subtitles: None,
            video_path: None,
            driver_copies: false,
            clock_origin: Duration::ZERO,
            clock_baseline_samples: 0,
            clock_floor: Duration::ZERO,
            file_start: Duration::ZERO,
            audio_latency: Duration::ZERO,
            latency_checked: None,
            free_run: None,
            last_audio_end: Duration::ZERO,
            audio_clock: FrameClock::default(),
            audio_tolerance: START_TOLERANCE,
            audio_fed: None,
            audio_dry_since: None,
            last_video_pts: None,
            last_video_presented_pts: None,
            paused: false,
            volume: 1.0,
            muted: false,
            cue: Some(Cue {
                target: None,
                awaiting: None,
                next: None,
            }),
            held_audio: VecDeque::new(),
            held_audio_rate: audio_rate,
            refresh_picture: false,
            seek_supported: true,
            executor_done: false,
            seen_audio: false,
            seen_video: false,
            tui_guard,
            last_status: Instant::now(),
            duration,
            media_controls,
            track_info,
            last_pushed_state: None,
            media_controls_pending_track: true,
        }
    }

    /// The sink was told to send surface pictures and holds the other
    /// end of `gate`: every one that arrives frees a slot of it.
    pub fn with_surface_gate(mut self, gate: std::sync::Arc<Gate>) -> Self {
        self.surface_gate = Some(GateKeeper(gate));
        self
    }

    #[cfg(oxideplay_egui)]
    pub fn set_subtitles(&mut self, subtitles: crate::subtitles::Subtitles) {
        self.subtitles = Some(subtitles);
    }

    pub fn output_info(&self) -> (Option<String>, Option<String>) {
        self.driver.engine_info()
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            self.driver.set_volume(0.0);
        } else {
            self.driver.set_volume(self.volume);
        }
    }

    /// Run the playback loop on the calling thread until the user
    /// quits or the executor reports finished. Owns the main thread's
    /// life — winit's macOS event loop must be pumped here.
    ///
    /// `Err` when something kept part of the media from being played; by
    /// then the rest of it has been.
    pub fn run(mut self) -> Result<()> {
        let tick_interval = Duration::from_millis(16);
        let status_interval = Duration::from_secs(1);

        // Optional per-section timing instrumentation. Set
        // OXIDEPLAY_PROFILE=1 to print rolled-up wall-time stats every 1s.
        let profile = std::env::var("OXIDEPLAY_PROFILE")
            .ok()
            .is_some_and(|v| !v.is_empty() && v != "0");
        let mut prof = ProfileBucket::new(profile);

        loop {
            let _tick_start = Instant::now();
            // 0a. First-time push of the cached track metadata to
            //     the OS Now Playing widget. Done lazily on the
            //     first iteration (rather than in `new`) so that
            //     the driver is fully initialised by then — on
            //     macOS the MediaPlayer.framework's
            //     defaultCenter expects a NSRunLoop, which winit
            //     spins up during its own setup.
            if self.media_controls_pending_track {
                self.media_controls.set_track(&self.track_info);
                let st = if self.paused {
                    PlaybackState::Paused
                } else {
                    PlaybackState::Playing
                };
                self.media_controls.set_playback_state(st);
                self.last_pushed_state = Some(st);
                self.media_controls_pending_track = false;
            }

            // 0b. Publish the latest player state to the driver so
            //    the on-screen overlay (winit/egui) can render it
            //    BEFORE we poll its events — egui needs to know the
            //    current play / pause / seek state to draw the right
            //    icons before it processes the user's click on them.
            let state = self.overlay_state();
            self.driver.set_overlay_state(state);

            // 0c. Push the current position to the OS widget. The
            //     impl rate-limits internally so calling every
            //     tick is fine.
            self.media_controls.set_position(self.time_shown());

            // 0d. Sync paused/playing state to the OS widget.
            //     `set_playback_state` is cheap when nothing
            //     changed (the impl compares against its cached
            //     state), but we still avoid the call when we
            //     haven't observed a transition.
            let want_state = if self.paused {
                PlaybackState::Paused
            } else {
                PlaybackState::Playing
            };
            if self.last_pushed_state != Some(want_state) {
                self.media_controls.set_playback_state(want_state);
                self.last_pushed_state = Some(want_state);
            }

            let t0 = Instant::now();
            // 1. Gather events (driver + tui + OS Now Playing).
            let mut events = self.driver.poll_events();
            prof.record(ProfSection::PollEvents, t0.elapsed());
            if self.tui_guard.is_some() {
                events.extend(tui::poll_events(Duration::ZERO));
            }
            // Pull every queued OS-side command (system media
            // keys, lock-screen scrub, Touch Bar) and translate
            // into PlayerEvents so the existing dispatch handles
            // them uniformly.
            while let Some(cmd) = self.media_controls.take_command() {
                match cmd {
                    MediaCommand::Play => {
                        if self.paused {
                            events.push(PlayerEvent::TogglePause);
                        }
                    }
                    MediaCommand::Pause => {
                        if !self.paused {
                            events.push(PlayerEvent::TogglePause);
                        }
                    }
                    MediaCommand::TogglePlayPause => {
                        events.push(PlayerEvent::TogglePause);
                    }
                    MediaCommand::Seek(secs) => {
                        events.push(PlayerEvent::SeekAbsolute(to_duration(secs)));
                    }
                    // Next / Previous have no engine equivalent
                    // today (no playlist) — drop them. Reserved
                    // for a follow-up that wires playlists.
                    MediaCommand::Next | MediaCommand::Previous => {}
                }
            }
            let mut keep_going = true;
            for ev in events {
                if !self.apply_event(ev) {
                    keep_going = false;
                    break;
                }
            }
            if !keep_going {
                // Best-effort cleanup. The executor handle's Drop sets
                // the abort flag and the worker tears down in the
                // background.
                self.exec_handle.request_abort();
                return Ok(());
            }

            // 2. Drain a bounded chunk of frames into our queues. If
            //    we're paused, skip — back-pressure naturally pins the
            //    executor — unless a seek still has to find its picture.
            let t0 = Instant::now();
            self.refresh_audio_latency();
            if !self.paused || self.cue.is_some() {
                self.pump_inbox()?;
            }
            if !self.paused {
                self.feed_audio()?;
                self.keep_clock_moving();
            }
            prof.record(ProfSection::PumpInbox, t0.elapsed());

            // 3. Trim + present video frames. With a real video sink,
            //    we trim stale frames and present at most one per
            //    tick (pts-paced). With a deadline-less sink (e.g.
            //    `--vo hash`), we MUST present every frame in order
            //    and skip the stale-trim — otherwise tick-to-tick
            //    jitter changes which frames get dropped, which makes
            //    the digest non-deterministic across runs.
            let t0 = Instant::now();
            if self.cue.is_none() && (!self.paused || self.refresh_picture) {
                let refresh = std::mem::take(&mut self.refresh_picture);
                if self.driver.video_drains_immediately() {
                    self.drain_video_queue()?;
                } else if refresh {
                    // Where the seek went, whatever the clock says: it
                    // may stand still.
                    if let Some(vf) = self.pop_video() {
                        self.present(&vf)?;
                    }
                } else {
                    self.trim_video_queue();
                    self.present_one_video_frame()?;
                }
            }
            prof.record(ProfSection::Present, t0.elapsed());

            // 4. Status output.
            let t0 = Instant::now();
            self.draw_status(status_interval);
            prof.record(ProfSection::Status, t0.elapsed());

            // 5. Exit conditions: executor done + everything played.
            let audio_drained = self.audio_drained();
            if self.executor_done
                && self.cue.is_none()
                && audio_drained
                && self.video_queue.is_empty()
                && !self.paused
            {
                break;
            }

            // 5b. Deadline-driven sleep. Sleep until either (a) the next
            //     queued video frame's pts target arrives, or (b) the
            //     routine ~16 ms tick elapses (whichever is sooner). This
            //     replaces a fixed `sleep(16 ms)` that, with 25 fps content
            //     (40 ms inter-frame interval), couldn't align itself to
            //     pts boundaries — frames went out up to one full tick
            //     early or late, surfacing as ±100 ms V-offset "galloping"
            //     in the status line.
            //
            //     The routine 16 ms cap is a floor on event-pump latency
            //     (key, mouse, window-resize): when there's no video
            //     frame queued (audio-only files, paused state), or when
            //     the next frame is far away, we still wake at least every
            //     16 ms to refresh the overlay UI and pump events.
            //
            //     We aim a hair (≈ 1 ms) BEFORE the target so that, after
            //     macOS's typical sleep overshoot, the loop's next
            //     `present_one_video_frame` finds the target essentially
            //     at `now`, and the tight 2 ms epsilon in
            //     `present_one_video_frame` gates the present accurately.
            //     A small minimum (500 µs) prevents busy-looping when the
            //     deadline has already passed.
            let t0 = Instant::now();
            let position_now = self.position();
            let sleep_dur = match self.next_video_target() {
                // The sooner a seek is through the better.
                _ if self.cue.is_some() => Duration::from_millis(1),
                Some(target) => {
                    let until = target
                        .saturating_sub(position_now)
                        .saturating_sub(Duration::from_millis(1));
                    until.min(tick_interval).max(Duration::from_micros(500))
                }
                None => tick_interval,
            };
            std::thread::sleep(sleep_dur);
            prof.record(ProfSection::Sleep, t0.elapsed());

            prof.record(ProfSection::Total, _tick_start.elapsed());
            prof.maybe_flush();
        }
        self.report()
    }

    /// Everything there was has been played. Was it everything there
    /// should have been?
    fn report(mut self) -> Result<()> {
        // Give the terminal back before anything is said.
        drop(self.tui_guard.take());
        let end = Self::frame_time(self.video_stream.as_ref(), self.last_video_pts);
        let end = self
            .last_audio_end
            .max(to_duration(end.unwrap_or_default()));
        let end = end.saturating_sub(self.file_start);
        // A sink blocked on a full channel would never come back, nor
        // one waiting for a surface to leave it.
        drop(self.surface_gate.take());
        drop(self.frames_rx);
        let stats = match self.exec_handle.stop_reporting() {
            Ok(stats) => stats,
            Err(f) if f.stage == FailureStage::Source => {
                return Err(Error::other(format!(
                    "the input could not be read past {}, it may be cut short or damaged: {}",
                    timings::format_duration(end),
                    f.error
                )));
            }
            Err(f) => {
                return Err(Error::other(format!(
                    "playback failed at {} ({} stage): {}",
                    timings::format_duration(end),
                    f.stage,
                    f.error
                )));
            }
        };
        if stats.packets_skipped > 0 {
            // One damaged packet is a glitch. A track of which nothing
            // came out was not played at all.
            for (stream, seen, name) in [
                (&self.video_stream, self.seen_video, "video"),
                (&self.audio_stream, self.seen_audio, "audio"),
            ] {
                if let Some(stream) = stream.as_ref().filter(|_| !seen) {
                    return Err(Error::other(format!(
                        "none of the {name} ({}) could be decoded",
                        stream.params.codec_id
                    )));
                }
            }
            eprintln!(
                "oxideplay: {} packets could not be decoded and were skipped",
                stats.packets_skipped
            );
        }
        Ok(())
    }

    // ───────────────────── internals ─────────────────────

    /// Decide whether `pump_inbox` should still be draining frames.
    ///
    /// Back-pressure rule: stop draining when EITHER the audio ring or
    /// the video queue is at its soft cap. Stopping the drain causes
    /// the bounded `frames_rx` to fill, which blocks the executor's
    /// mux-thread sender, which back-pressures the decoders.
    ///
    /// The pre-engine `player.rs` path used
    /// `try_recv_subset(want_audio, want_video)` to pick a single stream's
    /// next frame and could throttle each independently. The new
    /// `ChannelSink` multiplexes both streams onto a single bounded
    /// channel so we can't pick selectively — stopping the whole drain
    /// when EITHER side is full is functionally equivalent: the channel
    /// fills, the sender blocks, the decoder pipeline blocks. Audio is
    /// the master clock and keeps draining via the device callback, so
    /// `audio_low` always recovers within ~250 ms once the device
    /// consumes a chunk.
    ///
    /// The pre-fix `audio_low && video_full` (AND) silently dropped PCM
    /// samples once the audio ring hit its 4 s capacity on audio-only
    /// files: with no video stream `video_full` is always false, so the
    /// AND was always false, so the pump never throttled audio. Symptom:
    /// scrambled audio that appeared ~4 s into playback on any file
    /// where the decoder outpaced realtime — exactly the rhmst.mod /
    /// halluc.mod breakage the user reported. See
    /// `tests::audio_only_back_pressure_engages_on_audio_low` below.
    pub(crate) fn should_throttle_drain(
        audio_headroom_samples: u64,
        audio_headroom_floor: u64,
        video_queue_len: usize,
        video_queue_cap: usize,
    ) -> bool {
        let audio_low = audio_headroom_samples < audio_headroom_floor;
        let video_full = video_queue_len >= video_queue_cap;
        audio_low || video_full
    }

    /// Frames the video queue may hold, from the size of its pictures.
    ///
    /// Twice that while audio is running short: audio and video share
    /// one channel, so the audio the device is about to need may sit
    /// right behind the video frame that would be one too many.
    fn video_queue_cap(frame_bytes: usize, audio_short: bool) -> usize {
        let cap = (VIDEO_QUEUE_MAX_BYTES / frame_bytes.max(1))
            .clamp(VIDEO_QUEUE_MIN_FRAMES, VIDEO_QUEUE_MAX_FRAMES);
        if audio_short { cap * 2 } else { cap }
    }

    fn current_video_queue_cap(&self) -> usize {
        let frame_bytes = self
            .video_queue
            .back()
            .map_or(0, |q| q.picture.bytes(|| self.picture_bytes_estimate()));
        let audio_short = self.audio_stream.is_some()
            && self.driver.audio_queue_len_samples() < u64::from(self.audio_rate) / 2;
        Self::video_queue_cap(frame_bytes, audio_short)
    }

    /// What a picture of the video stream takes, when nothing better is
    /// known: three bytes a pixel, which covers 4:2:0 up to 16 bits.
    fn picture_bytes_estimate(&self) -> usize {
        self.video_stream.as_ref().map_or(0, |s| {
            let side = |v: Option<u32>| v.unwrap_or(0) as usize;
            side(s.params.width)
                .saturating_mul(side(s.params.height))
                .saturating_mul(3)
        })
    }

    /// Hand the clock over when the audio cannot drive it.
    ///
    /// The master clock counts the samples the device played, so it
    /// stops with them. That is right while the decoder is late. It is
    /// a dead end when no audio is coming: the track ended before the
    /// video, or a lot of video is queued and the next audio is further
    /// down the channel. The position then follows the wall clock until
    /// audio is queued again.
    fn keep_clock_moving(&mut self) {
        if self.audio_stream.is_none() || self.free_run.is_some() || self.cue.is_some() {
            return;
        }
        if !self.executor_done && !self.video_runs_ahead() {
            return;
        }
        self.driver.finish_audio_preroll();
        if self.driver.audio_queue_len_samples() == 0
            && self.held_audio.is_empty()
            // (Some drivers keep no count of what they have queued.)
            && self.audio_fed.is_none_or(|t| t.elapsed() > AUDIO_PAUSE)
            && !self.video_queue.is_empty()
        {
            self.free_run = Some(FreeRun {
                from: self.position(),
                since: Some(Instant::now()),
            });
        }
    }

    /// Is so much video waiting that audio should have come by now?
    fn video_runs_ahead(&self) -> bool {
        let at = |q: Option<&QueuedVideo>| {
            Self::frame_time(self.video_stream.as_ref(), q?.picture.pts()).map(to_duration)
        };
        let ahead = at(self.video_queue.back()).unwrap_or_default();
        let from = at(self.video_queue.front()).unwrap_or_default();
        ahead > from + VIDEO_LEAD || self.video_queue.len() >= self.current_video_queue_cap()
    }

    /// The driver's clock leads (again): the next sample it is given is
    /// the one of `at`.
    fn anchor_clock(&mut self, at: Duration) {
        self.clock_baseline_samples =
            (self.driver.master_clock_pos().as_secs_f64() * f64::from(self.audio_rate)) as u64;
        self.clock_origin = at;
        self.clock_floor = at;
        self.last_audio_end = at;
        self.audio_tolerance = START_TOLERANCE;
        self.free_run = None;
    }

    fn refresh_audio_latency(&mut self) {
        if self
            .latency_checked
            .is_some_and(|t| t.elapsed() < LATENCY_INTERVAL)
        {
            return;
        }
        self.latency_checked = Some(Instant::now());
        let latency = self.driver.audio_latency();
        if latency.abs_diff(self.audio_latency) > LATENCY_STEP {
            self.audio_latency = latency;
        }
    }

    fn pump_inbox(&mut self) -> Result<()> {
        // Bound the per-tick inbox drain so we don't starve the
        // event loop when the executor is producing fast.
        const PER_TICK_BUDGET: usize = 32;
        for _ in 0..PER_TICK_BUDGET {
            // On the way to a seek target nothing piles up: one picture
            // is kept, and the audio has its own limit.
            if self.cue.is_none()
                && Self::should_throttle_drain(
                    self.driver
                        .audio_headroom_samples()
                        .saturating_sub(self.held_samples()),
                    self.audio_headroom_floor(),
                    self.video_queue.len(),
                    self.current_video_queue_cap(),
                )
            {
                return Ok(());
            }

            let msg = match self.frames_rx.try_recv() {
                Ok(m) => m,
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(()),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.on_executor_done();
                    return Ok(());
                }
            };
            match msg {
                EngineMsg::Started(_) => {
                    // Already consumed by the entry point; ignore
                    // any duplicate Started messages defensively.
                }
                EngineMsg::StreamParams { kind: _, params } => {
                    // Stream state, not payload: applied even while a
                    // seek is pending (the frames after the barrier
                    // have this shape too).
                    self.on_stream_params(*params);
                }
                EngineMsg::Frame { kind: _, frame } => {
                    if frame.is_surface()
                        && let Some(gate) = &self.surface_gate
                    {
                        // Out of the channel, whatever becomes of it.
                        gate.0.release();
                    }
                    if self.awaiting_barrier() {
                        // Pre-barrier payload — drop it.
                        continue;
                    }
                    // Dispatch on the Frame variant, not the MuxTrack's
                    // declared kind: synthesised plain-playback uses
                    // `@display: {all: [...]}` which resolves to
                    // `MediaType::Unknown` while still emitting typed
                    // audio / video frames.
                    match frame {
                        Frame::Audio(af) => {
                            self.seen_audio = true;
                            self.hold_audio(af);
                        }
                        Frame::Video(vf) => {
                            self.seen_video = true;
                            if let Some(p) = vf.pts {
                                self.last_video_pts = Some(p);
                            }
                            // Decoders are responsible for emitting frames
                            // in display (POC) order — see oxideav-h264
                            // §C.4 bumping. Containers attach the
                            // composition pts (CTS) to the matching
                            // packet so the decoder doesn't need to
                            // reorder timestamps either. Both the
                            // real-time path and the hash sink can just
                            // append in arrival order now.
                            self.note_video_path(VideoPath::Memory);
                            self.queue_video(Picture::Memory(vf))?;
                        }
                        Frame::Surface(s) => {
                            self.seen_video = true;
                            if let Some(p) = s.pts {
                                self.last_video_pts = Some(p);
                            }
                            let kind = s.kind();
                            if !self.driver_surfaces.contains(&kind) {
                                // A window that was not up when the
                                // engine was built may be by now.
                                self.driver_surfaces = self.driver.accepted_surfaces();
                            }
                            if self.driver_surfaces.contains(&kind) {
                                self.note_video_path(match self.driver_copies {
                                    true => VideoPath::ReadBack(kind),
                                    false => VideoPath::InPlace(kind),
                                });
                                self.queue_video(Picture::Surface(s))?;
                            } else {
                                self.note_video_path(VideoPath::ReadBack(kind));
                                // Not a kind the driver draws: the
                                // picture is shown from memory, and the
                                // decoder gets its buffer back now.
                                let frame = s.to_video_frame()?;
                                drop(s);
                                self.queue_video(Picture::Memory(frame))?;
                            }
                        }
                        _ => {}
                    }
                }
                EngineMsg::Barrier(BarrierKind::SeekFlush {
                    generation,
                    landed_pts,
                    time_base,
                }) => {
                    // Match against the most recent seek we issued.
                    // If they line up, what follows is on the way to
                    // the target; if not (stale barrier), forward
                    // through.
                    if self
                        .cue
                        .as_ref()
                        .is_some_and(|c| c.awaiting == Some(generation))
                    {
                        self.on_seek_landed(to_duration(time_base.seconds_of(landed_pts)));
                    }
                }
                EngineMsg::Barrier(BarrierKind::SeekRejected { generation }) => {
                    // The demuxer reported that it can't seek (returns
                    // `Error::unsupported` from the default `Demuxer::seek_to`).
                    // Disable seek UI for the rest of the session so
                    // subsequent arrow / lock-screen scrub events
                    // silently no-op. The pipeline kept playing from
                    // the prior position; we DON'T re-anchor the
                    // clock — the in-flight frames are still on the
                    // original timeline.
                    if self
                        .cue
                        .as_ref()
                        .is_some_and(|c| c.awaiting == Some(generation))
                    {
                        self.seek_supported = false;
                        self.cue = None;
                        eprintln!(
                            "oxideplay: seek not supported for this stream — disabling seek UI"
                        );
                    }
                }
                // A seek issued in the meantime still gets its answer.
                EngineMsg::EndReached => self.executor_done = true,
                EngineMsg::Finished => self.on_executor_done(),
            }
            if self.cue.is_some() {
                self.finish_cue();
                if self.cue.is_none() && self.paused {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn on_executor_done(&mut self) {
        self.executor_done = true;
        if self.awaiting_barrier() {
            // The executor stopped before it got to the seek: no barrier
            // is coming.
            self.cue = None;
        }
        self.finish_cue();
    }

    /// Headroom below which the driver is left alone.
    fn audio_headroom_floor(&self) -> u64 {
        u64::from(self.audio_rate) / 4
    }

    fn held_samples(&self) -> u64 {
        self.held_audio
            .iter()
            .map(|h| match h {
                HeldAudio::Frame(f, _) => u64::from(f.samples),
                HeldAudio::Params(_) => 0,
            })
            .sum()
    }

    /// Give the driver the audio it has room for, each frame at the time
    /// its timestamp says.
    fn feed_audio(&mut self) -> Result<()> {
        while self.cue.is_none()
            && self.driver.audio_headroom_samples() >= self.audio_headroom_floor()
        {
            let (mut af, start) = match self.held_audio.pop_front() {
                None => break,
                Some(HeldAudio::Params(p)) => {
                    self.apply_audio_params(&p);
                    continue;
                }
                Some(HeldAudio::Frame(af, start)) => (af, start),
            };
            // Without a clock to follow, what is queued now is heard a
            // latency from now.
            let end = match self.free_run.is_some() {
                true => self.position() + self.audio_latency,
                false => self.last_audio_end,
            };
            let rate = f64::from(self.audio_rate.max(1));
            let samples = |d: Duration| (d.as_secs_f64() * rate).round() as u32;
            match self.fit_audio(&af, start, end) {
                Fit::Play => {}
                Fit::Trim(d) => audio_sync::trim_start(&mut af, samples(d)),
                Fit::Drop => continue,
                Fit::Pad(d) => {
                    let format = self
                        .audio_stream
                        .as_ref()
                        .and_then(|s| s.params.sample_format);
                    let quiet = audio_sync::silence(&af, format, samples(d.min(SILENCE_STEP)));
                    self.held_audio.push_front(HeldAudio::Frame(af, start));
                    self.queue_audio(end, &quiet)?;
                    self.audio_tolerance = START_TOLERANCE;
                    continue;
                }
                Fit::Jump => {
                    // What is queued belongs to the old timeline: play it
                    // out, then go on with the new one.
                    self.held_audio.push_front(HeldAudio::Frame(af, start));
                    if self.driver.audio_queue_len_samples() > 0 {
                        self.driver.finish_audio_preroll();
                        break;
                    }
                    self.anchor_clock(to_duration(start.unwrap_or_default()));
                    continue;
                }
            }
            self.queue_audio(end, &af)?;
        }
        Ok(())
    }

    fn fit_audio(&self, af: &AudioFrame, start: Option<f64>, end: Duration) -> Fit {
        let Some(start) = start.filter(|_| !self.driver.audio_drains_immediately()) else {
            return Fit::Play;
        };
        let len =
            Duration::from_secs_f64(f64::from(af.samples) / f64::from(self.audio_rate.max(1)));
        let tolerance = match self.free_run.is_some() {
            true => START_TOLERANCE,
            false => self.audio_tolerance,
        };
        match audio_sync::fit(end, start, len, tolerance) {
            // Leftovers from before a seek target, however far.
            Fit::Jump if start < end.as_secs_f64() && self.audio_tolerance == START_TOLERANCE => {
                Fit::Drop
            }
            // A long hole in the sound while the picture goes on is just
            // that: a title sequence without music, say.
            Fit::Jump if start > end.as_secs_f64() => {
                let picture = self
                    .video_queue
                    .front()
                    .map_or(self.last_video_pts, |q| q.picture.pts());
                match Self::frame_time(self.video_stream.as_ref(), picture) {
                    Some(at) if at + 1.0 < start => {
                        Fit::Pad(to_duration(start).saturating_sub(end))
                    }
                    _ => Fit::Jump,
                }
            }
            fit => fit,
        }
    }

    /// Queue `af` as the sound from stream time `at` on.
    fn queue_audio(&mut self, at: Duration, af: &AudioFrame) -> Result<()> {
        if self.free_run.is_some() {
            // Hand the clock back without a step.
            let now = self.position();
            self.anchor_clock(at);
            self.clock_floor = now;
        }
        self.last_audio_end =
            at + Duration::from_secs_f64(f64::from(af.samples) / f64::from(self.audio_rate.max(1)));
        self.audio_tolerance = DRIFT_TOLERANCE;
        self.audio_fed = Some(Instant::now());
        self.driver.queue_audio(af)
    }

    /// Time of a frame of `stream`, in seconds.
    fn frame_time(stream: Option<&StreamInfo>, pts: Option<i64>) -> Option<f64> {
        Some(stream?.time_base.seconds_of(pts?)).filter(|s| s.is_finite())
    }

    /// Take in a frame, less what is not to be heard at all.
    fn hold_audio(&mut self, mut af: AudioFrame) {
        let Some(time_base) = self.audio_stream.as_ref().map(|s| s.time_base) else {
            return;
        };
        let rate = self.held_audio_rate;
        let mut start = self.audio_clock.start_of(&af, time_base, rate);
        // Codecs need a run-up, and containers put it before 0: a few
        // packets at first, then the head of the one that crosses it.
        // (Decoders that remove it themselves move the timestamp along.)
        if let Some(early) = start.filter(|s| *s < 0.0)
            && !self.driver.audio_drains_immediately()
        {
            let samples = (-early * f64::from(rate)).round() as u32;
            if samples >= af.samples {
                return;
            }
            audio_sync::trim_start(&mut af, samples);
            start = Some(0.0);
        }
        // Nor is what is over before a seek target starts.
        let end = start.map(|s| s + f64::from(af.samples) / f64::from(rate.max(1)));
        let target = self.cue.as_ref().and_then(|c| c.target);
        if let (Some(end), Some(target)) = (end, target)
            && end <= target.as_secs_f64()
        {
            return;
        }
        self.held_audio.push_back(HeldAudio::Frame(af, start));
    }

    fn queue_video(&mut self, picture: Picture) -> Result<()> {
        let queued = QueuedVideo {
            picture,
            params: self.pending_video_params.take(),
        };
        if let Some(cue) = self.cue.as_mut() {
            if let Some(next) = cue.next.take() {
                // The user is still scrubbing. Decoding up to a target
                // that is already history would leave the picture frozen
                // for as long as the key is held: show the key frame the
                // seek landed on and go after the newest target.
                self.video_queue.push_back(queued);
                self.show_progress(next)?;
                if let Err(e) = self.start_seek(next) {
                    eprintln!("oxideplay: seek failed: {e}");
                }
                return Ok(());
            }
            // The picture of the target is the last one that starts at
            // or before it, so the newest candidate replaces the others.
            let at = Self::frame_time(self.video_stream.as_ref(), queued.picture.pts());
            if let Some(target) = cue.target
                && at.is_none_or(|at| at <= (target + PTS_SLACK).as_secs_f64())
            {
                self.clear_video_queue();
            }
        }
        self.video_queue.push_back(queued);
        Ok(())
    }

    /// The seek under way is given up for one to `target`. Show how far
    /// it got, unless the picture on screen is nearer already.
    fn show_progress(&mut self, target: Duration) -> Result<()> {
        let distance = |pts| {
            let at = Self::frame_time(self.video_stream.as_ref(), pts)?;
            Some((at - target.as_secs_f64()).abs())
        };
        let shown = distance(self.last_video_presented_pts);
        let got = distance(self.video_queue.back().and_then(|q| q.picture.pts()));
        if shown.is_none_or(|shown| got.is_none_or(|got| got < shown)) {
            self.drain_video_queue()?;
        }
        Ok(())
    }

    /// Playback is about to start. Is everything there that it needs?
    fn finish_cue(&mut self) {
        let Some(cue) = self.cue.as_ref().filter(|c| c.awaiting.is_none()) else {
            return;
        };
        let video = self.video_stream.as_ref();
        let first_sound = self.held_audio.iter().find_map(|h| match h {
            HeldAudio::Frame(_, start) => Some(*start),
            HeldAudio::Params(_) => None,
        });
        let picture = video.is_none()
            || self.video_queue.back().is_some_and(|q| {
                match (Self::frame_time(video, q.picture.pts()), cue.target) {
                    (Some(at), Some(target)) => {
                        at >= target.saturating_sub(PTS_SLACK).as_secs_f64()
                    }
                    _ => true,
                }
            });
        // At a target the picture is what takes long, and sound that is
        // late then is fitted in. The head of the file is where the
        // earlier of the two starts, so both have to be known.
        let sound = first_sound.is_some()
            || self.audio_stream.is_none()
            || (cue.target.is_some() && video.is_some());
        // One of them may not come for a while, or at all.
        let held = self.held_samples() as f64 / f64::from(self.held_audio_rate.max(1));
        let ready = (picture && sound)
            || held > CUE_AUDIO_MAX.as_secs_f64()
            || self.video_runs_ahead()
            || self.executor_done;
        if !ready {
            return;
        }
        let start = cue.target.unwrap_or_else(|| {
            // Timestamps below 0 are not meant to be presented.
            let picture = self.video_queue.front().and_then(|q| q.picture.pts());
            let picture = Self::frame_time(video, picture).unwrap_or(f64::INFINITY);
            let sound = first_sound.flatten().unwrap_or(f64::INFINITY);
            to_duration(sound.min(picture))
        });
        self.refresh_picture = cue.target.is_some();
        if cue.target.is_none() {
            self.file_start = start;
        }
        if cue.next.is_some_and(|next| self.start_seek(next).is_ok()) {
            return;
        }
        self.cue = None;
        self.anchor_clock(start);
    }

    /// A seek is under way whose barrier has not come yet: whatever
    /// arrives is from before it.
    fn awaiting_barrier(&self) -> bool {
        self.cue.as_ref().is_some_and(|c| c.awaiting.is_some())
    }

    fn present_one_video_frame(&mut self) -> Result<()> {
        let now = self.position();
        let video_tb = self.video_stream.as_ref().map(|s| s.time_base);
        // Tight epsilon: with deadline-driven sleep (`run` schedules its
        // tick to wake right before the next video target), we only ever
        // present a frame whose pts is essentially `now` or very slightly
        // in the past. Pre-fix this was 50 ms with a fixed 16 ms tick,
        // which let frames go out up to 50 ms early. 2 ms is well below
        // human perception (~40 ms) and tracks the deadline sleep's own
        // resolution overshoot on macOS.
        let epsilon = Duration::from_millis(2);
        // ONE frame per pass. The previous "burst-up-to-4" presented
        // multiple due frames in microseconds and then left a gap — that
        // micro-burst pattern reads as "frames in wrong order" to the
        // eye even though the queue was strictly pts-ordered. Trust the
        // deadline-driven sleep to wake us right before each frame's
        // target; if we're behind, the late-frame trim drops the stale
        // ones rather than dumping them all on the GPU at once.
        let Some(pts) = self.video_queue.front().map(|q| q.picture.pts()) else {
            return Ok(());
        };
        let pts_secs = match (pts, video_tb) {
            (Some(p), Some(tb)) => tb.seconds_of(p),
            _ => 0.0,
        };
        let target = if pts_secs.is_finite() && pts_secs > 0.0 {
            Duration::from_secs_f64(pts_secs)
        } else {
            Duration::ZERO
        };
        if target <= now + epsilon {
            let vf = self.pop_video().unwrap();
            self.present(&vf)?;
        }
        Ok(())
    }

    fn present(&mut self, q: &QueuedVideo) -> Result<()> {
        self.last_video_presented_pts = q.picture.pts();
        match &q.picture {
            Picture::Memory(frame) => self.driver.present_video(frame)?,
            Picture::Surface(surface) => {
                // A driver that asked may still have to copy one (a
                // buffer layout it cannot bind).
                let kind = surface.kind();
                if let Some(shown) = self.driver.present_surface(surface)? {
                    self.driver_copies = shown == Shown::Copied;
                    self.note_video_path(match shown {
                        Shown::InPlace => VideoPath::InPlace(kind),
                        Shown::Copied => VideoPath::ReadBack(kind),
                    });
                }
            }
        }
        Ok(())
    }

    /// Say, once per change, how the pictures get to the screen: when
    /// the first one arrives, and again should the driver end up taking
    /// them another way. Nothing is said when no surface was asked for:
    /// there is only one way then.
    fn note_video_path(&mut self, path: VideoPath) {
        if self.video_path == Some(path) {
            return;
        }
        self.video_path = Some(path);
        if self.surface_gate.is_none() {
            return;
        }
        if self.tui_guard.is_some() {
            // The terminal is in raw mode and its last row is the status
            // line: take that row, and leave it to be drawn again.
            eprint!("\r\x1b[2Koxideplay: video path: {path}\r\n");
        } else {
            eprintln!("oxideplay: video path: {path}");
        }
    }

    /// Fold a mid-stream shape change into the engine.
    ///
    /// * Audio: the change queues up behind the frames not handed to the
    ///   driver yet, see [`Self::apply_audio_params`].
    /// * Video: frames wait in `video_queue`, so the change rides with
    ///   the next frame and re-plans the renderer when that frame
    ///   leaves the queue.
    fn on_stream_params(&mut self, params: CodecParameters) {
        match params.media_type {
            MediaType::Audio => {
                if let Some(rate) = params.sample_rate.filter(|&r| r > 0) {
                    self.held_audio_rate = rate;
                }
                self.held_audio
                    .push_back(HeldAudio::Params(Box::new(params)));
            }
            MediaType::Video => {
                let Some(stream) = self.video_stream.as_ref() else {
                    return;
                };
                let base = self
                    .pending_video_params
                    .take()
                    .unwrap_or_else(|| stream.params.clone());
                let mut next = base;
                next.merge_output_params(&params);
                self.pending_video_params = Some(next);
            }
            _ => {}
        }
    }

    /// The frames from here on have a new shape: re-plan the driver
    /// (sample format / channels / layout for the routing, the rate for
    /// its resampler) and move the clock arithmetic to the new rate.
    fn apply_audio_params(&mut self, params: &CodecParameters) {
        let Some(stream) = self.audio_stream.as_mut() else {
            return;
        };
        stream.params.merge_output_params(params);
        if let Some(rate) = stream.params.sample_rate.filter(|&r| r > 0)
            && rate != self.audio_rate
        {
            // `position()` divides the seek baseline by the
            // rate: restate it at the new one.
            self.clock_baseline_samples = (self.clock_baseline_samples as u128 * u128::from(rate)
                / u128::from(self.audio_rate.max(1)))
                as u64;
            self.audio_rate = rate;
        }
        let layout = stream.params.resolved_layout();
        let p = stream.params.clone();
        self.driver.set_source_layout(layout);
        self.driver.set_source_audio_params(&p);
    }

    /// Take the next queued video frame, re-planning the driver first
    /// when it is the first frame of a new shape.
    fn pop_video(&mut self) -> Option<QueuedVideo> {
        let mut q = self.video_queue.pop_front()?;
        if let Some(p) = q.params.take() {
            self.apply_video_params(p);
        }
        Some(q)
    }

    fn apply_video_params(&mut self, params: CodecParameters) {
        self.driver.set_source_video_params(&params);
        if let Some(stream) = self.video_stream.as_mut() {
            stream.params = params;
        }
    }

    /// Drop every queued video frame (a seek), keeping the latest shape
    /// any of them carried: the frames after the barrier have it. A
    /// surface among them gives its decoder buffer back here.
    fn clear_video_queue(&mut self) {
        // (`Drain` removes every element, consumed or not.)
        let latest = self
            .video_queue
            .drain(..)
            .filter_map(|q| q.params)
            .next_back();
        if let Some(p) = latest {
            self.apply_video_params(p);
        }
    }

    /// Wall-clock target of the next queued video frame's pts. Used by
    /// the deadline-driven main-loop sleep so we wake right before each
    /// frame's presentation time instead of every fixed 16 ms tick.
    /// Returns `None` when there's no video queue, no front frame, or
    /// the front frame has no pts / no time_base — in which case the
    /// loop falls back to the routine 16 ms tick interval.
    fn next_video_target(&self) -> Option<Duration> {
        let tb = self.video_stream.as_ref().map(|s| s.time_base)?;
        let p = self.video_queue.front()?.picture.pts()?;
        let secs = tb.seconds_of(p);
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        Some(Duration::from_secs_f64(secs))
    }

    /// Hand every queued video frame to the driver in pts order
    /// without consulting the master clock. Used when the video
    /// engine has no real-time deadline (`--vo hash`).
    fn drain_video_queue(&mut self) -> Result<()> {
        while let Some(vf) = self.pop_video() {
            self.present(&vf)?;
        }
        Ok(())
    }

    /// Drop the frames that are too late to show — but never the newest
    /// one: when decoding is slower than real time every frame arrives
    /// late, and dropping them all would freeze the picture.
    fn trim_video_queue(&mut self) {
        let Some(tb) = self.video_stream.as_ref().map(|s| s.time_base) else {
            return;
        };
        let now = self.position();
        let due = |q: &QueuedVideo| to_duration(q.picture.pts().map_or(0.0, |p| tb.seconds_of(p)));
        while let (Some(front), Some(next)) = (self.video_queue.front(), self.video_queue.get(1)) {
            // Late, and not the picture of this moment any more: at one
            // picture per second it is up for longer than that.
            if due(front) + VIDEO_FRAME_MAX_BEHIND < now && due(next) <= now {
                // Dropped, but a shape it carried still applies.
                self.pop_video();
            } else {
                break;
            }
        }
    }

    fn apply_event(&mut self, ev: PlayerEvent) -> bool {
        match ev {
            PlayerEvent::Quit => return false,
            PlayerEvent::TogglePause => {
                self.paused = !self.paused;
                if let Some(f) = self.free_run.as_mut() {
                    f.set_paused(self.paused);
                }
                self.driver.set_paused(self.paused);
            }
            PlayerEvent::SeekRelative(d, dir) => {
                if !self.seek_supported {
                    return true;
                }
                let cur = self.position();
                let target = match dir {
                    SeekDir::Forward => cur + d,
                    SeekDir::Back => cur.saturating_sub(d),
                };
                if let Err(e) = self.apply_seek(target) {
                    if let Error::Unsupported(_) = e {
                        self.seek_supported = false;
                    } else {
                        eprintln!("oxideplay: seek failed: {e}");
                    }
                }
            }
            PlayerEvent::SeekAbsolute(target) => {
                if !self.seek_supported {
                    return true;
                }
                if let Err(e) = self.apply_seek(self.file_start + target) {
                    if let Error::Unsupported(_) = e {
                        self.seek_supported = false;
                    } else {
                        eprintln!("oxideplay: seek failed: {e}");
                    }
                }
            }
            PlayerEvent::VolumeDelta(d) => {
                self.volume = (self.volume + (d as f32) / 100.0).clamp(0.0, 1.0);
                if !self.muted {
                    self.driver.set_volume(self.volume);
                }
            }
            PlayerEvent::SetVolume(v) => {
                self.volume = v.clamp(0.0, 1.0);
                if !self.muted {
                    self.driver.set_volume(self.volume);
                }
            }
            #[cfg(oxideplay_egui)]
            PlayerEvent::ToggleSubtitles => {
                if let Some(subtitles) = self.subtitles.as_mut() {
                    subtitles.toggle();
                }
            }
            #[cfg(oxideplay_egui)]
            PlayerEvent::SubtitleDelay(delta) => {
                if let Some(subtitles) = self.subtitles.as_mut() {
                    subtitles.adjust_delay(delta);
                }
            }
            PlayerEvent::ToggleMute => {
                self.muted = !self.muted;
                if self.muted {
                    self.driver.set_volume(0.0);
                } else {
                    self.driver.set_volume(self.volume);
                }
            }
        }
        true
    }

    /// Build a fresh `OverlayState` snapshot from current engine state.
    /// Called every tick before pushing it to the driver.
    fn overlay_state(&mut self) -> OverlayState {
        let video_size =
            self.video_stream
                .as_ref()
                .and_then(|s| match (s.params.width, s.params.height) {
                    (Some(w), Some(h)) => Some((w, h)),
                    _ => None,
                });
        let codec_name = self
            .video_stream
            .as_ref()
            .map(|s| s.params.codec_id.to_string())
            .or_else(|| {
                self.audio_stream
                    .as_ref()
                    .map(|s| s.params.codec_id.to_string())
            });
        let position = self.time_shown();
        OverlayState {
            playing: !self.paused,
            position,
            #[cfg(oxideplay_egui)]
            subtitle: self.subtitles.as_mut().and_then(|s| s.at(position)),
            #[cfg(oxideplay_egui)]
            captions_enabled: self.subtitles.as_ref().map(|s| s.enabled()),
            #[cfg(oxideplay_egui)]
            subtitle_delay_feedback: self.subtitles.as_ref().and_then(|s| s.delay_feedback()),
            duration: self.duration,
            volume: self.volume,
            muted: self.muted,
            video_size,
            codec_name,
            seekable: self.seek_supported,
        }
    }

    fn apply_seek(&mut self, target: Duration) -> Result<()> {
        // Past the end is the end. (Demuxers land on their last key
        // frame, or refuse.)
        let target = self
            .duration
            .map_or(target, |d| target.min(self.file_start + d));
        if let Some(cue) = self.cue.as_mut() {
            let no_picture = self.video_stream.is_some() && self.video_queue.is_empty();
            if cue.awaiting.is_some() || cue.next.is_some() || no_picture {
                // One seek at a time, until there is a picture to show
                // for it: a held key asks for more than can be answered,
                // and only the last target counts.
                cue.next = Some(target);
                return Ok(());
            }
            self.show_progress(target)?;
        }
        self.start_seek(target)
    }

    fn start_seek(&mut self, target: Duration) -> Result<()> {
        let (stream_idx, tb) = if let Some(v) = &self.video_stream {
            (v.index, v.time_base)
        } else if let Some(a) = &self.audio_stream {
            (a.index, a.time_base)
        } else {
            return Err(Error::unsupported("nothing to seek"));
        };
        let pts = (target.as_secs_f64() / tb.as_rational().as_f64()).round() as i64;
        let generation = self.exec_handle.seek_with_generation(stream_idx, pts, tb)?;
        // Drop pre-seek video buffers immediately; the audio already
        // queued to the device plays until the seek lands, and
        // everything still in flight is dropped as it arrives.
        self.clear_video_queue();
        self.clear_held_audio();
        self.cue = Some(Cue {
            target: Some(target),
            awaiting: Some(generation),
            next: None,
        });
        Ok(())
    }

    /// The demuxer has moved; the next frames lead up to the target.
    fn on_seek_landed(&mut self, landed: Duration) {
        // Up to 4 s of the old position are still queued, and the clock
        // counts what is played.
        self.driver.flush_audio();
        self.executor_done = false;
        self.free_run = None;
        self.last_video_pts = None;
        let Some(cue) = self.cue.as_mut() else {
            return;
        };
        cue.awaiting = None;
        // Nothing to show or play before the file's first key frame.
        cue.target = cue.target.max(Some(landed));
        self.audio_clock.seeked(landed);
        // Without pictures there is nothing to show on the way.
        if self.video_stream.is_none()
            && let Some(next) = cue.next.take()
            && let Err(e) = self.start_seek(next)
        {
            eprintln!("oxideplay: seek failed: {e}");
        }
    }

    /// Drop the audio not handed to the driver yet, keeping the shape
    /// changes among it: what follows has the latest one.
    fn clear_held_audio(&mut self) {
        for held in std::mem::take(&mut self.held_audio) {
            if let HeldAudio::Params(p) = held {
                self.apply_audio_params(&p);
            }
        }
    }

    fn position(&self) -> Duration {
        if let Some(cue) = self.cue.as_ref() {
            // Where we are going, so that the next key press counts from
            // there.
            return cue.next.or(cue.target).unwrap_or(self.clock_origin);
        }
        if let Some(f) = self.free_run.as_ref() {
            return f.position();
        }
        position_from(
            self.clock_origin,
            self.driver.master_clock_pos(),
            self.clock_baseline_samples,
            self.audio_rate,
        )
        .saturating_sub(self.audio_latency)
        .max(self.clock_floor)
    }

    /// [`Self::position`] as the user counts it, from the file's start.
    fn time_shown(&self) -> Duration {
        self.position().saturating_sub(self.file_start)
    }

    fn audio_drained(&mut self) -> bool {
        if self.audio_stream.is_none() {
            return true;
        }
        // "Nothing queued" only means "played out" once audio has
        // arrived — or once the executor is done: a track whose every
        // packet the decoder refused never delivers a frame, and
        // waiting for one would keep the player alive forever.
        let dry = (self.last_audio_end > Duration::ZERO || self.executor_done)
            && self.driver.audio_queue_len_samples() == 0
            && self.held_audio.is_empty();
        if !dry {
            self.audio_dry_since = None;
            return false;
        }
        // The end is still on its way through the device.
        let since = self.audio_dry_since.get_or_insert_with(Instant::now);
        since.elapsed() >= self.audio_latency
    }

    fn draw_status(&mut self, status_interval: Duration) {
        let now = Instant::now();
        let snap = self.timings();
        let drift_str = timings::format_drift(self.position(), &snap);
        let due = now.duration_since(self.last_status) >= status_interval;
        if due {
            self.last_status = now;
        }
        if self.tui_guard.is_some() {
            let _ = tui::draw_status(
                self.time_shown(),
                self.duration,
                self.paused,
                self.volume,
                self.seek_supported,
                Some(&drift_str),
            );
            return;
        }
        if due {
            let dur = self
                .duration
                .map(timings::format_duration)
                .unwrap_or_else(|| "?".into());
            eprintln!(
                "oxideplay: {} / {}  vol {:>3}%  {}{}",
                timings::format_duration(self.time_shown()),
                dur,
                (self.volume * 100.0).round() as i32,
                drift_str,
                if self.paused { "  [paused]" } else { "" },
            );
        }
    }

    fn timings(&self) -> timings::PlayerTimings {
        fn to_dur(pts: Option<i64>, s: Option<&StreamInfo>) -> Option<Duration> {
            let (p, s) = (pts?, s?);
            let secs = s.time_base.seconds_of(p);
            if secs.is_finite() && secs >= 0.0 {
                Some(Duration::from_secs_f64(secs))
            } else {
                None
            }
        }
        timings::PlayerTimings {
            audio: if self.last_audio_end > Duration::ZERO {
                Some(self.last_audio_end)
            } else {
                None
            },
            video_decoded: to_dur(self.last_video_pts, self.video_stream.as_ref()),
            video_presented: to_dur(self.last_video_presented_pts, self.video_stream.as_ref()),
            video_queue_len: self.video_queue.len(),
        }
    }
}

/// Playback about to start.
///
/// For a seek its barrier is awaited first, then frames are dropped up
/// to the target. Position and overlay show the target from the start.
struct Cue {
    /// Where to start. `None` at the head of the file: at the first
    /// timestamp of any track, which is not known in advance (0 in most
    /// files, but broadcast recordings start anywhere).
    target: Option<Duration>,
    /// Generation of the barrier not seen yet.
    awaiting: Option<u32>,
    /// Newer target, asked for while the barrier was awaited.
    next: Option<Duration>,
}

/// Audio the driver has not been given yet.
enum HeldAudio {
    /// A frame and its start in seconds, if known.
    Frame(AudioFrame, Option<f64>),
    /// The frames after this have a new shape.
    Params(Box<CodecParameters>),
}

/// Seconds to a `Duration`; nonsense and what lies before 0 is 0.
fn to_duration(secs: f64) -> Duration {
    Duration::try_from_secs_f64(secs).unwrap_or_default()
}

/// Wall-clock position, for the stretches the audio clock cannot cover.
struct FreeRun {
    /// Position when `since` was taken.
    from: Duration,
    /// `None` while paused.
    since: Option<Instant>,
}

impl FreeRun {
    fn position(&self) -> Duration {
        self.from + self.since.map_or(Duration::ZERO, |t| t.elapsed())
    }

    fn set_paused(&mut self, paused: bool) {
        self.from = self.position();
        self.since = (!paused).then(Instant::now);
    }
}

/// One decoded picture waiting in the engine's video queue.
struct QueuedVideo {
    picture: Picture,
    /// The stream's new shape when this is the first frame after a
    /// mid-stream change.
    params: Option<CodecParameters>,
}

// ───────────────────── per-section profiler ─────────────────────

#[derive(Clone, Copy)]
enum ProfSection {
    PollEvents,
    PumpInbox,
    Present,
    Status,
    Sleep,
    Total,
}

struct ProfileBucket {
    enabled: bool,
    last_flush: Instant,
    counts: [u64; 6],
    nanos: [u64; 6],
    /// Per-section worst-case duration in this 1 s flush window.
    max_nanos: [u64; 6],
}

impl ProfileBucket {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last_flush: Instant::now(),
            counts: [0; 6],
            nanos: [0; 6],
            max_nanos: [0; 6],
        }
    }

    fn record(&mut self, section: ProfSection, elapsed: Duration) {
        if !self.enabled {
            return;
        }
        let idx = section as usize;
        let n = elapsed.as_nanos() as u64;
        self.counts[idx] += 1;
        self.nanos[idx] += n;
        if n > self.max_nanos[idx] {
            self.max_nanos[idx] = n;
        }
    }

    fn maybe_flush(&mut self) {
        if !self.enabled {
            return;
        }
        if self.last_flush.elapsed() < Duration::from_secs(1) {
            return;
        }
        let names = ["poll", "pump", "pres", "stat", "slep", "total"];
        let mut parts: Vec<String> = Vec::new();
        for (i, n) in names.iter().enumerate() {
            let c = self.counts[i].max(1);
            let avg_us = self.nanos[i] as f64 / c as f64 / 1000.0;
            let max_us = self.max_nanos[i] as f64 / 1000.0;
            parts.push(format!("{}=avg{:.0}us/max{:.0}us", n, avg_us, max_us));
        }
        eprintln!(
            "oxideplay: PROFILE {} ticks={}",
            parts.join(" "),
            self.counts[5]
        );
        for slot in self.counts.iter_mut() {
            *slot = 0;
        }
        for slot in self.nanos.iter_mut() {
            *slot = 0;
        }
        for slot in self.max_nanos.iter_mut() {
            *slot = 0;
        }
        self.last_flush = Instant::now();
    }
}

/// Compute the engine's wall-clock position from the four pieces of
/// state the engine carries: the seek anchor (`clock_origin`), the
/// driver's current master-clock reading (`raw_master`), the driver
/// reading captured at the moment of the last anchor
/// (`clock_baseline_samples`, converted to samples so it survives any
/// non-integer audio rate), and the source's `audio_rate`.
///
/// Position = `clock_origin + (raw_master − baseline_as_duration)`.
/// Saturating subtraction guards against the rare case where the
/// driver reports a slightly-smaller clock than at anchor capture (a
/// late audio-thread wake-up after seek can do this).
///
/// Split out of [`PlayerEngine::position`] so a unit test can pin the
/// post-seek anchor invariant without spinning up an executor / sink /
/// runtime. See the `position_reads_landed_immediately_after_seek`
/// test below.
fn position_from(
    clock_origin: Duration,
    raw_master: Duration,
    clock_baseline_samples: u64,
    audio_rate: u32,
) -> Duration {
    let base = Duration::from_secs_f64(clock_baseline_samples as f64 / audio_rate.max(1) as f64);
    clock_origin + raw_master.saturating_sub(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin the back-pressure gate. Pre-fix this was `audio_low &&
    /// video_full`, so an audio-only file (`video_queue_len = 0`,
    /// `video_queue_cap = 60`) would NEVER throttle the drain even
    /// when the audio ring was completely full. Symptom: PCM samples
    /// silently dropped at the `producer.push_slice` site in
    /// `sysaudio_ao::queue`, which the user heard as scrambled audio
    /// starting ~4 s into playback (the moment the 4 s audio ring
    /// filled). The OR fix throttles whenever EITHER side is at its
    /// soft cap, restoring per-stream back-pressure semantics.
    #[test]
    fn audio_only_back_pressure_engages_on_audio_low() {
        // No video queue (audio-only file) + audio ring nearly empty
        // (1 sample of headroom, floor at 11025) → drain MUST throttle.
        assert!(
            PlayerEngine::should_throttle_drain(1, 11025, 0, 60),
            "audio-only path failed to throttle on audio_low — \
             back-pressure regression (the rhmst.mod / halluc.mod scramble bug)"
        );
        // Healthy headroom + empty video queue → drain freely.
        assert!(
            !PlayerEngine::should_throttle_drain(176_400, 11025, 0, 60),
            "engine throttled with plenty of headroom — would stall playback"
        );
    }

    #[test]
    fn video_only_back_pressure_engages_on_video_full() {
        // Video queue full + plenty of audio headroom (or no audio at
        // all — `audio_headroom_samples` returns u64::MAX in that case)
        // → throttle.
        assert!(PlayerEngine::should_throttle_drain(u64::MAX, 11025, 60, 60));
        assert!(!PlayerEngine::should_throttle_drain(
            u64::MAX,
            11025,
            10,
            60
        ));
    }

    #[test]
    fn video_queue_cap_follows_the_picture_size() {
        let cap = PlayerEngine::video_queue_cap;
        // 720p and below keep the full depth, bigger pictures are held
        // to the same memory.
        assert_eq!(cap(1280 * 720 * 3 / 2, false), VIDEO_QUEUE_MAX_FRAMES);
        for bytes in [1920 * 1080 * 3 / 2, 3840 * 2160 * 3 / 2, 3840 * 2160 * 3] {
            assert!(cap(bytes, false) * bytes <= VIDEO_QUEUE_MAX_BYTES);
            assert!(cap(bytes, false) >= 20);
            assert_eq!(cap(bytes, true), 2 * cap(bytes, false));
        }
        // An empty queue has no size to go by; absurd sizes still play.
        assert_eq!(cap(0, false), VIDEO_QUEUE_MAX_FRAMES);
        assert_eq!(cap(usize::MAX, false), VIDEO_QUEUE_MIN_FRAMES);
    }

    #[test]
    fn free_run_advances_only_while_playing() {
        let mut f = FreeRun {
            from: Duration::from_secs(3),
            since: Some(Instant::now()),
        };
        std::thread::sleep(Duration::from_millis(20));
        assert!(f.position() >= Duration::from_millis(3020));
        f.set_paused(true);
        let held = f.position();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(f.position(), held);
        f.set_paused(false);
        assert!(f.position() >= held);
    }

    #[test]
    fn mixed_audio_video_back_pressure_engages_on_either() {
        // Both full → throttle.
        assert!(PlayerEngine::should_throttle_drain(1, 11025, 60, 60));
        // Audio low, video healthy → throttle (audio side).
        assert!(PlayerEngine::should_throttle_drain(1, 11025, 10, 60));
        // Video full, audio healthy → throttle (video side).
        assert!(PlayerEngine::should_throttle_drain(176_400, 11025, 60, 60));
        // Both healthy → drain.
        assert!(!PlayerEngine::should_throttle_drain(176_400, 11025, 10, 60));
    }

    /// Atomic seek anchor: at the moment `on_seek_landed(landed)`
    /// fires, [`PlayerEngine::position`] must read EXACTLY `landed` —
    /// not "wait for the next audio packet's pts then guess from
    /// there" (which is the pre-fix behaviour and was 50-200 ms off
    /// because video lands on a keyframe ≤ target while audio lands
    /// on the next packet ≥ target).
    ///
    /// We pin the invariant by exercising the pure helper that
    /// `position` delegates to: simulate the snapshot
    /// `on_seek_landed` takes (driver master clock == X right after
    /// seek → `clock_baseline_samples = X * audio_rate`, `clock_origin
    /// = landed`), then assert `position_from` reads back `landed`
    /// for that same `X`. Result: zero drift the instant the barrier
    /// fires; subsequent drift is purely the real-time elapsed since
    /// the seek.
    #[test]
    fn position_reads_landed_immediately_after_seek() {
        // Source @ 48 kHz, driver clock @ 5.000s at seek capture.
        let audio_rate: u32 = 48_000;
        let raw_at_seek = Duration::from_secs_f64(5.000);
        // The pipeline's SeekFlush barrier surfaced landed_pts = 1500
        // ticks @ tb 1/100 (a 1/100 tb is common for ISO/MP4 audio);
        // converted to a Duration that's exactly 15.000 s.
        let landed = Duration::from_secs_f64(15.000);
        // `on_seek_landed` would set:
        //   clock_baseline_samples = raw_at_seek_secs * audio_rate
        //   clock_origin           = landed
        let clock_baseline_samples = (raw_at_seek.as_secs_f64() * audio_rate as f64) as u64;
        let clock_origin = landed;
        // Right after the seek (driver master clock hasn't advanced
        // past `raw_at_seek` yet) — position MUST read `landed`.
        let pos = position_from(
            clock_origin,
            raw_at_seek,
            clock_baseline_samples,
            audio_rate,
        );
        let drift = pos.abs_diff(landed);
        assert!(
            drift < Duration::from_micros(50),
            "post-seek position {pos:?} drifted from announced landing {landed:?} by {drift:?}; \
             atomic seek anchor must be exact"
        );

        // 250 ms of real-time elapses → position must advance by
        // exactly 250 ms (clock_origin pinned, raw_master + 250 ms).
        let raw_later = raw_at_seek + Duration::from_millis(250);
        let pos_later = position_from(clock_origin, raw_later, clock_baseline_samples, audio_rate);
        let expected = landed + Duration::from_millis(250);
        let drift_later = pos_later.abs_diff(expected);
        assert!(
            drift_later < Duration::from_micros(50),
            "post-seek position after 250 ms ({pos_later:?}) must read {expected:?} — \
             clock_origin pinned, advance comes from raw_master delta"
        );
    }

    /// Independent regression for the saturating subtraction in
    /// `position_from`: even if the driver's master clock briefly
    /// dips below the seek-capture baseline (a late audio-thread
    /// wake-up after seek can do that on macOS), `position` must
    /// not panic or wrap — it just reads back the anchor.
    #[test]
    fn position_clamps_when_master_clock_dips_below_baseline() {
        let audio_rate: u32 = 48_000;
        let raw_at_seek = Duration::from_secs_f64(5.000);
        let landed = Duration::from_secs_f64(15.000);
        let clock_baseline_samples = (raw_at_seek.as_secs_f64() * audio_rate as f64) as u64;
        let clock_origin = landed;
        // Master clock momentarily 1 ms BELOW the baseline.
        let raw_dip = raw_at_seek - Duration::from_millis(1);
        let pos = position_from(clock_origin, raw_dip, clock_baseline_samples, audio_rate);
        assert_eq!(
            pos, landed,
            "saturating subtraction must clamp negative deltas to zero — \
             position should stay at the anchor, not wrap"
        );
    }

    /// Documentation: the SeekFlush match arm converts `landed_pts`
    /// (i64, in `time_base` units) to a `Duration` via the same
    /// formula the rest of the engine uses for pts → wall-clock.
    /// This test pins that conversion against the engine's
    /// position helper, so a future tb refactor can't quietly drift
    /// the two formulas apart.
    #[test]
    fn landed_pts_conversion_matches_position_helper() {
        use oxideav_core::{Rational, TimeBase};
        // tb = 1/90000 (typical MPEG-TS clock); landed_pts = 90_000
        // ticks ⇒ 1.000 s.
        let tb = TimeBase(Rational::new(1, 90_000));
        let landed_pts: i64 = 90_000;
        let landed_dur = Duration::from_secs_f64((landed_pts as f64) * tb.as_rational().as_f64());
        assert_eq!(landed_dur, Duration::from_secs(1));

        // Pin the post-seek `position_from` against `landed_dur` to
        // demonstrate the seam: the engine first builds `landed_dur`
        // from `landed_pts × tb`, then `on_seek_landed(landed_dur)`
        // sets it as the anchor, and `position()` reads it back.
        let audio_rate: u32 = 48_000;
        let raw_at_seek = Duration::from_secs_f64(2.5);
        let baseline = (raw_at_seek.as_secs_f64() * audio_rate as f64) as u64;
        let pos = position_from(landed_dur, raw_at_seek, baseline, audio_rate);
        let drift = pos.abs_diff(landed_dur);
        assert!(
            drift < Duration::from_micros(50),
            "tb→Duration conversion mismatch — position read {pos:?} but landed was {landed_dur:?}"
        );
    }
}
