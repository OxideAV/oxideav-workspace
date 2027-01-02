//! Map container stream numbers and language tags to executor ordinals.

use super::{is_null_sink, stream_duration};
use std::time::Duration;

#[derive(clap::Args, Debug, Default)]
pub(super) struct TrackSelection {
    /// Select an audio track by the container stream number shown by --dry-run.
    #[arg(long, value_name = "N", conflicts_with_all = ["job", "inline", "audio_language"])]
    audio_stream: Option<u32>,
    /// Select the first decodable audio track with this exact language tag (case-insensitive).
    #[arg(long, value_name = "TAG", conflicts_with_all = ["job", "inline"], value_parser = clap::builder::NonEmptyStringValueParser::new())]
    audio_language: Option<String>,
    /// Select a video track by the container stream number shown by --dry-run.
    #[arg(long, value_name = "N", conflicts_with_all = ["job", "inline", "no_video"])]
    video_stream: Option<u32>,
}

impl TrackSelection {
    pub(super) fn specified(&self) -> bool {
        self.audio_stream.is_some() || self.audio_language.is_some() || self.video_stream.is_some()
    }

    pub(super) fn validate_outputs(
        &self,
        ao: &str,
        vo: &str,
        no_video: bool,
    ) -> oxideav_core::Result<()> {
        if (self.audio_stream.is_some() || self.audio_language.is_some()) && is_null_sink(ao) {
            return Err(oxideav_core::Error::invalid(
                "audio selection requires an enabled audio output",
            ));
        }
        if self.video_stream.is_some() && (is_null_sink(vo) || no_video) {
            return Err(oxideav_core::Error::invalid(
                "video selection requires an enabled video output",
            ));
        }
        Ok(())
    }
}

/// Which tracks the synthesised playback job maps. `audio` / `video`
/// hold the 0-based ordinal (within that media type) of the stream
/// to play, `None` when the kind is unwanted, absent or undecodable.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PlaybackPlan {
    pub(super) audio: Option<u32>,
    pub(super) video: Option<u32>,
    /// Why a track was skipped — printed before playback starts.
    pub(super) notes: Vec<String>,
    /// No stream list was available: map every stream (`all`) and
    /// let the executor sort it out.
    pub(super) blind: bool,
}

impl PlaybackPlan {
    pub(super) fn selected<'a>(
        &self,
        streams: &'a [oxideav_core::StreamInfo],
    ) -> impl Iterator<Item = &'a oxideav_core::StreamInfo> + use<'a> {
        use oxideav_core::MediaType;
        [
            (MediaType::Audio, self.audio),
            (MediaType::Video, self.video),
        ]
        .into_iter()
        .filter_map(|(kind, index)| {
            streams
                .iter()
                .filter(|s| s.params.media_type == kind)
                .nth(index? as usize)
        })
    }

    pub(super) fn duration(&self, streams: &[oxideav_core::StreamInfo]) -> Option<Duration> {
        self.selected(streams).filter_map(stream_duration).max()
    }
}

/// Pick the audio and video streams to play. Data, subtitle and
/// unknown tracks are never mapped — the executor would otherwise
/// look for a decoder for them and fail the whole job (`codec not
/// found: text` on an MP4 timecode track). Within a kind the first
/// stream with a registered decoder wins; when none has one the kind
/// is dropped with a note instead of failing the other track.
pub(super) fn plan_playback(
    streams: Option<&[oxideav_core::StreamInfo]>,
    codecs: Option<&oxideav_core::CodecRegistry>,
    want_audio: bool,
    want_video: bool,
    tracks: &TrackSelection,
) -> oxideav_core::Result<PlaybackPlan> {
    use oxideav_core::MediaType;
    let Some(streams) = streams else {
        if tracks.specified() {
            return Err(oxideav_core::Error::invalid(
                "track selection requires a readable stream list",
            ));
        }
        return Ok(PlaybackPlan {
            audio: want_audio.then_some(0),
            video: want_video.then_some(0),
            notes: Vec::new(),
            blind: true,
        });
    };
    // Frame sources have already decoded their output.
    let playable = |codec: &oxideav_core::CodecId| codecs.is_none_or(|reg| reg.has_decoder(codec));
    let mut plan = PlaybackPlan::default();
    let mut missing: Vec<String> = Vec::new();
    for (kind, wanted, requested, slot) in [
        (
            MediaType::Audio,
            want_audio,
            tracks.audio_stream,
            &mut plan.audio,
        ),
        (
            MediaType::Video,
            want_video,
            tracks.video_stream,
            &mut plan.video,
        ),
    ] {
        if !wanted {
            continue;
        }
        let pool: Vec<&oxideav_core::StreamInfo> = streams
            .iter()
            .filter(|s| s.params.media_type == kind)
            .collect();
        // Container numbers can be sparse. The executor expects an ordinal
        // among all tracks of one kind, including undecodable ones.
        if let Some(index) = requested {
            let ordinal = pool.iter().position(|s| s.index == index).ok_or_else(|| {
                oxideav_core::Error::invalid(format!("no {kind:?} stream #{index} (see --dry-run)"))
            })?;
            let codec = &pool[ordinal].params.codec_id;
            if !playable(codec) {
                return Err(oxideav_core::Error::CodecNotFound(format!(
                    "{codec} for {kind:?} stream #{index}"
                )));
            }
            *slot = Some(ordinal as u32);
            continue;
        }
        if kind == MediaType::Audio
            && let Some(tag) = tracks.audio_language.as_deref()
        {
            let ordinal = pool
                .iter()
                .position(|s| {
                    s.params
                        .language
                        .as_deref()
                        .is_some_and(|lang| lang.eq_ignore_ascii_case(tag))
                        && playable(&s.params.codec_id)
                })
                .ok_or_else(|| {
                    oxideav_core::Error::invalid(format!(
                        "no decodable audio stream with language {tag:?} (see --dry-run)"
                    ))
                })?;
            *slot = Some(ordinal as u32);
            continue;
        }
        if pool.is_empty() {
            continue;
        }
        match pool.iter().position(|s| playable(&s.params.codec_id)) {
            Some(ordinal) => {
                *slot = Some(ordinal as u32);
                if ordinal > 0 {
                    plan.notes.push(format!(
                        "no decoder for {kind:?} codec `{}` — playing {kind:?} stream #{} instead",
                        pool[0].params.codec_id, pool[ordinal].index
                    ));
                }
            }
            None => {
                let codec = pool[0].params.codec_id.to_string();
                plan.notes.push(format!(
                    "no decoder for {kind:?} codec `{codec}` — skipping {kind:?}"
                ));
                missing.push(codec);
            }
        }
    }
    if plan.audio.is_none() && plan.video.is_none() {
        let kinds: Vec<String> = streams
            .iter()
            .map(|s| format!("{:?}:{}", s.params.media_type, s.params.codec_id))
            .collect();
        return Err(if missing.is_empty() {
            oxideav_core::Error::invalid(format!(
                "no playable audio or video stream (streams: {})",
                kinds.join(", ")
            ))
        } else {
            oxideav_core::Error::CodecNotFound(missing.join(", "))
        });
    }
    Ok(plan)
}
