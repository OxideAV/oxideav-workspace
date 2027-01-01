//! Shared speaker routing for SDL2 and sysaudio playback.
//!
//! Keep matching channel counts intact. For stereo output, fold the
//! centre and surround speakers into the front pair. A forced mode
//! requests stereo at device open, even on a multichannel device.
//! Headphone detection is available through sysaudio on macOS.

use oxideav_core::{AudioFrame, ChannelLayout, ChannelPosition, Error, Result, SampleFormat};

use crate::drivers::audio_convert::interleave;

/// User-facing downmix mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownmixMode {
    /// Lo/Ro: industry-standard stereo downmix per ATSC A/52 §7.7.2.
    /// Surround channels are mixed in with -3 dB attenuation, centre
    /// at -3 dB, LFE dropped. Best general-purpose mode for speakers.
    LoRo,
    /// Lt/Rt: matrix-encoded stereo downmix carrying surround info that
    /// a Pro Logic decoder can re-extract. Useful when feeding a
    /// downstream surround-decoding amplifier.
    LtRt,
    /// Naive arithmetic mean across all source channels — used for the
    /// stereo→mono drop and as a generic fallback when no surround
    /// matrix is appropriate.
    Average,
    /// Headphone mix with crossfeed and wider surround panning.
    Binaural,
}

impl DownmixMode {
    pub fn name(&self) -> &'static str {
        match self {
            Self::LoRo => "loro",
            Self::LtRt => "ltrt",
            Self::Average => "average",
            Self::Binaural => "binaural",
        }
    }
}

impl std::str::FromStr for DownmixMode {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "loro" | "lo/ro" => Ok(Self::LoRo),
            "ltrt" | "lt/rt" => Ok(Self::LtRt),
            "average" | "avg" | "mean" => Ok(Self::Average),
            "binaural" | "hrtf" => Ok(Self::Binaural),
            other => Err(format!(
                "unknown downmix mode '{other}' — pick loro, ltrt, average, or binaural"
            )),
        }
    }
}

/// User policy for the routing decision. Resolved from `--downmix` and
/// `--no-downmix` at CLI parse time; the engine then asks the router
/// what to do with each frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DownmixPolicy {
    /// Pick automatically based on (source, device, headphones).
    #[default]
    Auto,
    /// Forced mode — applied regardless of headphones / device.
    Force(DownmixMode),
    /// `--no-downmix` — never insert any downmix; if the device can't
    /// take the source layout the open will fail (caller's
    /// responsibility to surface the error).
    Forbid,
}

impl DownmixPolicy {
    pub fn device_channels(self, source: u16, max: u16) -> Result<u16> {
        let requested = match self {
            Self::Force(_) => source.min(2),
            _ => source,
        }
        .clamp(1, max);
        self.check_channels(source, requested)?;
        Ok(requested)
    }

    /// Check the negotiated count too. In particular, never push six
    /// interleaved samples into a two-channel ring as three frames.
    pub fn check_channels(self, source: u16, device: u16) -> Result<()> {
        if self == Self::Forbid && source > device {
            return Err(Error::other(format!(
                "--no-downmix needs {source} channels, output supports {device}"
            )));
        }
        if matches!(self, Self::Force(_)) && source > 2 && device != 2 {
            return Err(Error::other(format!(
                "--downmix needs stereo output, device opened {device} channels"
            )));
        }
        Ok(())
    }
}

/// Output of the headphone probe. `Unknown` is the safe default —
/// triggers non-binaural downmix paths.
///
/// `Yes` and `No` are only constructed on macOS today (the
/// `headphones_macos` probe wraps CoreAudio); the Linux/Windows
/// stubs always return `Unknown`. The `dead_code` allow keeps the
/// variants reachable so the routing logic + tests + future
/// platform probes can still match against them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(dead_code)]
pub enum HeadphoneStatus {
    /// We're confident the active output is a headphone (wired,
    /// USB headphone, or recognised wireless headphone like AirPods).
    Yes,
    /// We're confident the active output is NOT a headphone (built-in
    /// speakers / HDMI / line out).
    No,
    /// Probe couldn't determine. Treated as `No` for the binaural
    /// gating decision.
    #[default]
    Unknown,
}

impl HeadphoneStatus {
    pub fn is_headphone(self) -> bool {
        matches!(self, Self::Yes)
    }
}

/// Routing decision computed once per (source, device, headphone) tuple.
/// Stable across many frames — the engine only recomputes when one of
/// the three inputs changes. `Passthrough` is the cheap fast path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Routing {
    /// Source and device match — feed frames through verbatim.
    Passthrough,
    /// Apply the downmix matrix for `mode`, producing `out_channels`
    /// per output frame. The destination layout is implied by the
    /// device channel count.
    Downmix {
        mode: DownmixMode,
        out_channels: u16,
    },
}

/// The decision-tree implementation. Pure function; testable without
/// any device.
pub fn decide_routing(
    src: ChannelLayout,
    dst_channels: u16,
    headphones: HeadphoneStatus,
    policy: DownmixPolicy,
) -> Routing {
    // 1. User overrides take priority over automatic picks.
    match policy {
        DownmixPolicy::Forbid if src.channel_count() >= dst_channels => {
            return Routing::Passthrough;
        }
        DownmixPolicy::Force(mode) => {
            // Even a forced mode is a no-op when source already matches
            // device — saves a buffer copy per frame.
            if src.channel_count() == dst_channels {
                return Routing::Passthrough;
            }
            return Routing::Downmix {
                mode,
                out_channels: dst_channels,
            };
        }
        DownmixPolicy::Auto | DownmixPolicy::Forbid => {}
    }

    // 2. Same channel count → passthrough. Note we compare by count
    //    rather than layout equality because LoRo/LtRt/Stereo all share
    //    count=2 and are interchangeable as device targets.
    if src.channel_count() == dst_channels {
        return Routing::Passthrough;
    }

    // 3. Down to stereo from surround → headphone-aware pick.
    if dst_channels == 2 && src.is_surround() {
        let mode = if headphones.is_headphone() {
            DownmixMode::Binaural
        } else {
            DownmixMode::LoRo
        };
        return Routing::Downmix {
            mode,
            out_channels: 2,
        };
    }

    // 4. Down to mono → average.
    if dst_channels == 1 {
        return Routing::Downmix {
            mode: DownmixMode::Average,
            out_channels: 1,
        };
    }

    // 5. Surround51 → Surround50 (drop LFE) — handled by LoRo logic
    //    rebuilt for 5ch out via the generic path. No dedicated mode;
    //    the matrix at apply time treats `out_channels=5` correctly.
    //    Same for any other channel-count downsize where neither side
    //    is stereo: fall through to Average as a safe default.
    Routing::Downmix {
        mode: DownmixMode::Average,
        out_channels: dst_channels,
    }
}

/// Scratch space and speaker coefficients belong to the output device.
/// Rebuild the matrix when the source or routing decision changes.
#[derive(Default)]
pub struct AudioRouter {
    samples: Vec<f32>,
    mapped: Vec<f32>,
    plan: Option<(MixKey, Mix)>,
}

type MixKey = (u16, ChannelLayout, Routing);

enum Mix {
    Stereo { weights: Vec<[f32; 2]>, mean: bool },
    Map(Vec<Option<usize>>),
}

impl Mix {
    fn new(src: usize, layout: ChannelLayout, mode: DownmixMode, out_channels: u16) -> Self {
        let dst = usize::from(out_channels.max(1));
        if dst <= 2 && src >= dst {
            let named = !layout.positions().is_empty();
            let mean = dst == 1 || mode == DownmixMode::Average || !named;
            let voices = (0..src)
                .filter(|&c| !layout.position(c).is_some_and(|p| p.is_lfe()))
                .count()
                .max(1);
            let weights: Vec<_> = (0..src)
                .map(|i| {
                    let pos = layout.position(i);
                    if pos.is_some_and(|p| p.is_lfe()) {
                        [0.0; 2]
                    } else if mean {
                        [1.0 / voices as f32; 2]
                    } else {
                        stereo_weights(pos, mode)
                    }
                })
                .collect();
            return Self::Stereo { weights, mean };
        }
        // For wider devices, route by speaker position. Keep LFE in its
        // correct slot when reducing a height layout to its base speakers.
        let dest = ChannelLayout::from_count(out_channels);
        let mapping: Vec<_> = (0..dst)
            .map(|i| {
                if layout.positions().is_empty() || dest.positions().is_empty() {
                    return (i < src).then_some(i);
                }
                dest.position(i).and_then(|pos| layout.index_of(pos))
            })
            .collect();
        Self::Map(mapping)
    }
}

impl AudioRouter {
    pub fn route(
        &mut self,
        frame: &AudioFrame,
        format: SampleFormat,
        channels: u16,
        layout: ChannelLayout,
        routing: Routing,
    ) -> &mut [f32] {
        let samples = &mut self.samples;
        interleave(frame, format, channels, samples);
        let Routing::Downmix { mode, out_channels } = routing else {
            return samples;
        };
        let src = usize::from(channels.max(1));
        let dst = usize::from(out_channels.max(1));
        let key = (channels, layout, routing);
        if self.plan.as_ref().is_none_or(|(prior, _)| *prior != key) {
            self.plan = Some((key, Mix::new(src, layout, mode, out_channels)));
        }
        match &self.plan.as_ref().unwrap().1 {
            Mix::Stereo { weights, mean } => {
                // Let the compiler unroll common surround layouts.
                match (src, dst, *mean) {
                    (6, 2, false) => mix_stereo(samples, weights, 6, 2, false),
                    (8, 2, false) => mix_stereo(samples, weights, 8, 2, false),
                    _ => mix_stereo(samples, weights, src, dst, *mean),
                }
                samples.truncate(samples.len() / src * dst);
                samples
            }
            Mix::Map(_) if src == 1 && dst == 2 => {
                // Expand in reverse so the source stays intact until read.
                let len = samples.len();
                samples.resize(len * 2, 0.0);
                for i in (0..len).rev() {
                    let value = samples[i];
                    samples[i * 2] = value;
                    samples[i * 2 + 1] = value;
                }
                samples
            }
            Mix::Map(mapping) => {
                self.mapped.clear();
                self.mapped.reserve(samples.len() / src * dst);
                for input in samples.chunks_exact(src) {
                    self.mapped.extend(
                        mapping
                            .iter()
                            .map(|idx| idx.and_then(|i| input.get(i)).copied().unwrap_or_default()),
                    );
                }
                &mut self.mapped
            }
        }
    }
}

#[inline]
fn mix_stereo(samples: &mut [f32], weights: &[[f32; 2]], src: usize, dst: usize, mean: bool) {
    let weights = &weights[..src];
    for frame in 0..samples.len() / src {
        let current = &samples[frame * src..][..src];
        let mut l = 0.0;
        let mut r = 0.0;
        for (&value, &[left, right]) in current.iter().zip(weights) {
            l += value * left;
            r += value * right;
        }
        samples[frame * dst] = if mean { l } else { soft_clip(l) };
        if dst == 2 {
            samples[frame * dst + 1] = if mean { r } else { soft_clip(r) };
        }
    }
}

fn stereo_weights(pos: Option<ChannelPosition>, mode: DownmixMode) -> [f32; 2] {
    use ChannelPosition::*;
    const C: f32 = std::f32::consts::FRAC_1_SQRT_2;
    const CROSS: f32 = 0.501_187_2;
    let Some(pos) = pos else {
        return [0.5; 2];
    };
    match pos {
        FrontLeft => [1.0, 0.0],
        FrontRight => [0.0, 1.0],
        FrontCenter => [C, C],
        SideLeft | SideRight | BackLeft | BackRight | BackCenter if mode == DownmixMode::LtRt => {
            [-C, C]
        }
        SideLeft | BackLeft if mode == DownmixMode::Binaural => [1.0, CROSS],
        SideRight | BackRight if mode == DownmixMode::Binaural => [CROSS, 1.0],
        SideLeft | BackLeft | WideLeft | TopFrontLeft | TopSideLeft | TopBackLeft => [C, 0.0],
        SideRight | BackRight | WideRight | TopFrontRight | TopSideRight | TopBackRight => [0.0, C],
        BackCenter => [C, C],
        _ => [0.5; 2],
    }
}

/// Linear through half scale, with a smooth transition to saturation.
fn soft_clip(s: f32) -> f32 {
    if s.abs() <= 0.5 {
        s
    } else {
        (0.5 + 0.5 * ((s.abs() - 0.5) * 2.0).tanh()).copysign(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_on_matching_layout() {
        // Stereo → stereo, no override → passthrough.
        assert_eq!(
            decide_routing(
                ChannelLayout::Stereo,
                2,
                HeadphoneStatus::Unknown,
                DownmixPolicy::Auto
            ),
            Routing::Passthrough
        );
        // 5.1 → 5.1 device → passthrough even on headphones.
        assert_eq!(
            decide_routing(
                ChannelLayout::Surround51,
                6,
                HeadphoneStatus::Yes,
                DownmixPolicy::Auto
            ),
            Routing::Passthrough
        );
    }

    #[test]
    fn surround_to_speakers_picks_loro() {
        let r = decide_routing(
            ChannelLayout::Surround51,
            2,
            HeadphoneStatus::No,
            DownmixPolicy::Auto,
        );
        assert_eq!(
            r,
            Routing::Downmix {
                mode: DownmixMode::LoRo,
                out_channels: 2
            }
        );
    }

    #[test]
    fn surround_to_headphones_picks_binaural() {
        let r = decide_routing(
            ChannelLayout::Surround51,
            2,
            HeadphoneStatus::Yes,
            DownmixPolicy::Auto,
        );
        assert_eq!(
            r,
            Routing::Downmix {
                mode: DownmixMode::Binaural,
                out_channels: 2
            }
        );
    }

    #[test]
    fn unknown_headphones_treated_as_speakers() {
        let r = decide_routing(
            ChannelLayout::Surround51,
            2,
            HeadphoneStatus::Unknown,
            DownmixPolicy::Auto,
        );
        assert_eq!(
            r,
            Routing::Downmix {
                mode: DownmixMode::LoRo,
                out_channels: 2
            }
        );
    }

    #[test]
    fn forced_binaural_overrides_speakers() {
        let r = decide_routing(
            ChannelLayout::Surround51,
            2,
            HeadphoneStatus::No,
            DownmixPolicy::Force(DownmixMode::Binaural),
        );
        assert_eq!(
            r,
            Routing::Downmix {
                mode: DownmixMode::Binaural,
                out_channels: 2
            }
        );
    }

    #[test]
    fn forbid_keeps_passthrough_even_on_mismatch() {
        // The `Forbid` policy never inserts a downmix — if the device
        // can't open at the source layout, that's a separate error
        // raised at open time, not silently masked here.
        assert_eq!(
            decide_routing(
                ChannelLayout::Surround51,
                2,
                HeadphoneStatus::No,
                DownmixPolicy::Forbid
            ),
            Routing::Passthrough
        );
    }

    #[test]
    fn stereo_to_mono_uses_average() {
        let r = decide_routing(
            ChannelLayout::Stereo,
            1,
            HeadphoneStatus::Unknown,
            DownmixPolicy::Auto,
        );
        assert_eq!(
            r,
            Routing::Downmix {
                mode: DownmixMode::Average,
                out_channels: 1
            }
        );
    }

    #[test]
    fn surround51_to_surround50_drops_lfe_via_average() {
        let r = decide_routing(
            ChannelLayout::Surround51,
            5,
            HeadphoneStatus::Unknown,
            DownmixPolicy::Auto,
        );
        assert_eq!(
            r,
            Routing::Downmix {
                mode: DownmixMode::Average,
                out_channels: 5
            }
        );
    }

    fn apply_routing(
        frame: &AudioFrame,
        format: SampleFormat,
        channels: u16,
        layout: ChannelLayout,
        routing: Routing,
    ) -> Vec<f32> {
        AudioRouter::default()
            .route(frame, format, channels, layout, routing)
            .to_vec()
    }

    #[test]
    fn route_changes_rebuild_the_matrix_and_discard_old_samples() {
        let mut router = AudioRouter::default();
        let frame = make_frame(6, &[0.2, 0.1, 0.3, 0.9, 0.4, 0.5]);
        for (mode, out_channels) in [
            (DownmixMode::LoRo, 2),
            (DownmixMode::LtRt, 2),
            (DownmixMode::Average, 5),
            (DownmixMode::Average, 1),
        ] {
            let routing = Routing::Downmix { mode, out_channels };
            let expected = apply_routing(
                &frame,
                SampleFormat::F32,
                6,
                ChannelLayout::Surround51,
                routing,
            );
            for _ in 0..2 {
                let actual = router.route(
                    &frame,
                    SampleFormat::F32,
                    6,
                    ChannelLayout::Surround51,
                    routing,
                );
                assert_eq!(actual, expected);
                actual.fill(0.0);
            }
        }
    }

    fn make_frame(channels: u16, planar_samples: &[f32]) -> AudioFrame {
        // Build an interleaved F32 frame.
        let n = planar_samples.len() / channels as usize;
        let mut bytes = Vec::with_capacity(planar_samples.len() * 4);
        for s in planar_samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        AudioFrame {
            samples: n as u32,
            pts: None,
            data: vec![bytes],
        }
    }

    #[test]
    fn loro_matrix_5_1_to_stereo_sane_levels() {
        // One sample per channel, 5.1 layout: L=0.5, R=0.5, C=0.5,
        // LFE=1.0 (should be ignored), Ls=0.25, Rs=0.25.
        let frame = make_frame(6, &[0.5, 0.5, 0.5, 1.0, 0.25, 0.25]);
        let out = apply_routing(
            &frame,
            SampleFormat::F32,
            6,
            ChannelLayout::from_count(6),
            Routing::Downmix {
                mode: DownmixMode::LoRo,
                out_channels: 2,
            },
        );
        assert_eq!(out.len(), 2);
        // Lo = L + 0.7071*C + 0.7071*Ls = 0.5 + 0.354 + 0.177 = 1.031;
        // soft-clipped to remain below unity.
        assert!(out[0] > 0.5 && out[0] < 1.0, "got Lo={}", out[0]);
        assert!(out[1] > 0.5 && out[1] < 1.0, "got Ro={}", out[1]);
        // LFE never makes it through.
        let dc_only = make_frame(6, &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        let dc_out = apply_routing(
            &dc_only,
            SampleFormat::F32,
            6,
            ChannelLayout::from_count(6),
            Routing::Downmix {
                mode: DownmixMode::LoRo,
                out_channels: 2,
            },
        );
        assert_eq!(dc_out, vec![0.0, 0.0]);
    }

    #[test]
    fn passthrough_round_trips_stereo_f32() {
        let frame = make_frame(2, &[0.25, -0.25, 0.5, -0.5]);
        let out = apply_routing(
            &frame,
            SampleFormat::F32,
            2,
            ChannelLayout::Stereo,
            Routing::Passthrough,
        );
        assert_eq!(out, vec![0.25, -0.25, 0.5, -0.5]);
    }

    #[test]
    fn average_to_mono_drops_lfe() {
        // 5.1: L=R=C=Ls=Rs=0.4, LFE=1.0. Mean of non-LFE = 0.4.
        let frame = make_frame(6, &[0.4, 0.4, 0.4, 1.0, 0.4, 0.4]);
        let out = apply_routing(
            &frame,
            SampleFormat::F32,
            6,
            ChannelLayout::Surround51,
            Routing::Downmix {
                mode: DownmixMode::Average,
                out_channels: 1,
            },
        );
        assert_eq!(out.len(), 1);
        assert!((out[0] - 0.4).abs() < 1e-5, "expected ~0.4, got {}", out[0]);
    }

    #[test]
    fn downmix_mode_parses_from_str() {
        use std::str::FromStr;
        assert_eq!(DownmixMode::from_str("loro").unwrap(), DownmixMode::LoRo);
        assert_eq!(DownmixMode::from_str("LoRo").unwrap(), DownmixMode::LoRo);
        assert_eq!(DownmixMode::from_str("lo/ro").unwrap(), DownmixMode::LoRo);
        assert_eq!(
            DownmixMode::from_str("binaural").unwrap(),
            DownmixMode::Binaural
        );
        assert!(DownmixMode::from_str("garbage").is_err());
    }
    #[test]
    fn output_policy_is_checked_before_and_after_negotiation() {
        let forced = DownmixPolicy::Force(DownmixMode::LtRt);
        assert_eq!(forced.device_channels(6, 8).unwrap(), 2);
        assert_eq!(forced.device_channels(1, 8).unwrap(), 1);
        assert!(forced.check_channels(6, 6).is_err());
        assert_eq!(DownmixPolicy::Auto.device_channels(6, 8).unwrap(), 6);
        assert_eq!(DownmixPolicy::Auto.device_channels(6, 2).unwrap(), 2);
        assert!(DownmixPolicy::Forbid.device_channels(6, 2).is_err());
        assert!(DownmixPolicy::Forbid.device_channels(10, 8).is_err());
        assert!(DownmixPolicy::Forbid.check_channels(6, 2).is_err());
    }

    #[test]
    fn surround_modes_keep_dialogue_and_handle_surround_polarity() {
        // Centre, left surround, right surround, LFE.
        let mut signals = [0.0; 24];
        for (i, ch) in [2, 4, 5, 3].into_iter().enumerate() {
            signals[6 * i + ch] = 0.25;
        }
        let frame = make_frame(6, &signals);
        let route = |mode| {
            apply_routing(
                &frame,
                SampleFormat::F32,
                6,
                ChannelLayout::Surround51,
                Routing::Downmix {
                    mode,
                    out_channels: 2,
                },
            )
        };
        let c = 0.25 * std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(route(DownmixMode::LoRo), [c, c, c, 0.0, 0.0, c, 0.0, 0.0]);
        assert_eq!(route(DownmixMode::LtRt), [c, c, -c, c, -c, c, 0.0, 0.0]);
        assert_eq!(
            route(DownmixMode::Average),
            [0.05, 0.05, 0.05, 0.05, 0.05, 0.05, 0.0, 0.0]
        );
        let phones = route(DownmixMode::Binaural);
        assert_eq!(phones[0..2], [c, c]);
        assert!(phones[2] > phones[3] && phones[3] > 0.0);
        assert_eq!(phones[4..6], [phones[3], phones[2]]);
        assert_eq!(phones[6..], [0.0, 0.0]);
    }

    #[test]
    fn routing_preserves_device_frame_width_and_speaker_positions() {
        let mix = |layout: ChannelLayout, dst, signals: &[f32]| {
            let count = layout.channel_count();
            let frame = make_frame(count, signals);
            apply_routing(
                &frame,
                SampleFormat::F32,
                count,
                layout,
                decide_routing(layout, dst, HeadphoneStatus::No, DownmixPolicy::Auto),
            )
        };
        assert_eq!(
            mix(ChannelLayout::Mono, 2, &[0.25, -0.5]),
            [0.25, 0.25, -0.5, -0.5]
        );
        assert_eq!(
            mix(ChannelLayout::DiscreteN(4), 2, &[0.0, 0.5, 0.25, 0.25]),
            [0.25; 2]
        );
        assert_eq!(
            mix(
                ChannelLayout::Surround51,
                5,
                &[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]
            ),
            [0.1, 0.2, 0.3, 0.5, 0.6]
        );
        assert_eq!(
            mix(
                ChannelLayout::Surround512,
                6,
                &[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]
            ),
            [0.1, 0.2, 0.3, 0.4, 0.5, 0.6]
        );
        let height = mix(
            ChannelLayout::Surround512,
            2,
            &[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.25, 0.0],
        );
        assert!(height[0] > 0.0 && height[1] == 0.0);
        for &layout in ChannelLayout::NAMED {
            for dst in 1..=8 {
                let n = layout.channel_count() as usize;
                let out = mix(layout, dst, &vec![0.1; n * 3]);
                assert_eq!(out.len(), 3 * dst as usize);
                assert!(
                    out.chunks_exact(dst as usize)
                        .all(|chunk| chunk == &out[..dst as usize])
                );
            }
        }
    }

    #[test]
    fn soft_limiter_is_monotone_across_the_knee() {
        let mut prev = -1.0;
        for step in -3000..=3000 {
            let s = step as f32 / 1000.0;
            let y = soft_clip(s);
            assert!(y >= prev && y <= 1.0);
            assert_eq!(y, -soft_clip(-s));
            if s.abs() <= 0.5 {
                assert_eq!(y, s);
            }
            prev = y;
        }
    }
}
