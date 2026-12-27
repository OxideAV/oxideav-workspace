//! `JobSink` implementation that forwards executor events to the
//! main-thread [`crate::engine::PlayerEngine`] via a bounded channel.
//!
//! This is the only sink oxideplay registers — both plain playback
//! (`oxideplay file.mp4`) and `--job` / `--inline` flow through the
//! same path. The executor runs on a worker thread, the engine runs
//! on the main thread, the bounded channel between them provides
//! natural pause/back-pressure.

use std::sync::Arc;
use std::sync::mpsc::SyncSender;

use oxideav::pipeline::{BarrierKind, JobSink};
use oxideav_core::{
    CodecParameters, Error, Frame, MediaType, Packet, Result, StreamInfo, SurfaceKind,
};

use crate::engine::EngineMsg;
use crate::surfaces::Gate;

/// Cross-thread sink: forwards every JobSink callback into a
/// `SyncSender<EngineMsg>` consumed by [`crate::engine::PlayerEngine`].
///
/// Holds no driver / non-Send state — driver ownership lives entirely
/// on the main thread inside the engine.
pub struct ChannelSink {
    tx: SyncSender<EngineMsg>,
    /// The surface kinds the decoders are asked for, and the bound on
    /// how many of them wait in the channel. `None`: pictures in memory
    /// only.
    surfaces: Option<(Vec<SurfaceKind>, Arc<Gate>)>,
    debug: bool,
    seen_audio: usize,
    seen_video: usize,
}

impl ChannelSink {
    pub fn new(tx: SyncSender<EngineMsg>) -> Self {
        let debug = std::env::var("OXIDEPLAY_SINK_DEBUG")
            .ok()
            .filter(|v| !v.is_empty() && v != "0")
            .is_some();
        Self {
            tx,
            surfaces: None,
            debug,
            seen_audio: 0,
            seen_video: 0,
        }
    }

    /// Ask the decoders for surface pictures of `kinds` (see
    /// [`crate::surfaces`]). `gate` bounds the ones in the channel; the
    /// engine holds its other end.
    pub fn with_surfaces(mut self, kinds: Vec<SurfaceKind>, gate: Arc<Gate>) -> Self {
        self.surfaces = (!kinds.is_empty()).then_some((kinds, gate));
        self
    }
}

impl JobSink for ChannelSink {
    fn start(&mut self, streams: &[StreamInfo]) -> Result<()> {
        if self.debug {
            eprintln!("[sink] start: {} streams", streams.len());
        }
        self.tx
            .send(EngineMsg::Started(streams.to_vec()))
            .map_err(|_| Error::other("oxideplay: engine receiver dropped before start"))
    }

    fn write_packet(&mut self, _kind: MediaType, _pkt: &Packet) -> Result<()> {
        // The `@display` reserved sink consumes raw frames. Any
        // path that delivers packets here has been mis-configured
        // (e.g. user wrote `codec: copy` for a file output that's
        // actually pointed at the player). Fail loudly with the
        // same message the legacy `PlayerSink` used.
        Err(Error::unsupported(
            "oxideplay: @display sink needs decoded frames; \
             remove `codec` or set it to the source codec with a decoder",
        ))
    }

    fn write_frame(&mut self, kind: MediaType, frame: &Frame) -> Result<()> {
        self.write_frame_owned(kind, frame.clone())
    }

    fn write_frame_owned(&mut self, kind: MediaType, frame: Frame) -> Result<()> {
        if self.debug {
            match &frame {
                Frame::Audio(af) => {
                    self.seen_audio += 1;
                    if self.seen_audio <= 5 || self.seen_audio.is_multiple_of(50) {
                        eprintln!(
                            "[sink] audio frame #{} samples={} pts={:?}",
                            self.seen_audio, af.samples, af.pts
                        );
                    }
                }
                Frame::Video(vf) => {
                    self.seen_video += 1;
                    if self.seen_video <= 5 || self.seen_video.is_multiple_of(50) {
                        eprintln!(
                            "[sink] video frame #{} planes={} pts={:?}",
                            self.seen_video,
                            vf.planes.len(),
                            vf.pts
                        );
                    }
                }
                Frame::Surface(s) => {
                    self.seen_video += 1;
                    if self.seen_video <= 5 || self.seen_video.is_multiple_of(50) {
                        eprintln!(
                            "[sink] video surface #{} kind={} pts={:?}",
                            self.seen_video,
                            s.kind(),
                            s.pts
                        );
                    }
                }
                _ => {}
            }
        }
        if frame.is_surface()
            && let Some((_, gate)) = &self.surfaces
            && !gate.admit()
        {
            return Err(Error::other("oxideplay: engine receiver dropped"));
        }
        self.tx
            .send(EngineMsg::Frame { kind, frame })
            .map_err(|_| Error::other("oxideplay: engine receiver dropped"))
    }

    fn accepted_surfaces(&self) -> Vec<SurfaceKind> {
        self.surfaces
            .as_ref()
            .map(|(kinds, _)| kinds.clone())
            .unwrap_or_default()
    }

    fn stream_params(&mut self, kind: MediaType, params: &CodecParameters) -> Result<()> {
        // A mid-stream shape change (the decoder's `Frame::StreamParams`
        // event): forwarded in order with the frames so the engine
        // re-plans the driver exactly where the new shape starts.
        if self.debug {
            eprintln!(
                "[sink] stream params: {:?} {:?}x{:?} {:?} / {:?} Hz {:?} ch {:?} (after audio={} video={})",
                params.media_type,
                params.width,
                params.height,
                params.pixel_format,
                params.sample_rate,
                params.channels,
                params.sample_format,
                self.seen_audio,
                self.seen_video
            );
        }
        self.tx
            .send(EngineMsg::StreamParams {
                kind,
                params: Box::new(params.clone()),
            })
            .map_err(|_| Error::other("oxideplay: engine receiver dropped"))
    }

    fn barrier(&mut self, kind: BarrierKind) -> Result<()> {
        if self.debug {
            eprintln!("[sink] barrier: {:?}", kind);
        }
        self.tx
            .send(EngineMsg::Barrier(kind))
            .map_err(|_| Error::other("oxideplay: engine receiver dropped during barrier"))
    }

    fn interactive(&self) -> bool {
        // The user may seek for as long as something is left to play,
        // which is long after the executor has read the last packet.
        true
    }

    fn end_reached(&mut self) -> Result<()> {
        if self.debug {
            eprintln!(
                "[sink] end: audio={} video={}",
                self.seen_audio, self.seen_video
            );
        }
        self.tx
            .send(EngineMsg::EndReached)
            .map_err(|_| Error::other("oxideplay: engine receiver dropped at the end"))
    }

    fn finish(&mut self) -> Result<()> {
        if self.debug {
            eprintln!(
                "[sink] finish: total audio={} video={}",
                self.seen_audio, self.seen_video
            );
        }
        // Best-effort: if the engine has already exited, swallow
        // the disconnection error so the executor can wind down
        // cleanly.
        let _ = self.tx.send(EngineMsg::Finished);
        Ok(())
    }
}
