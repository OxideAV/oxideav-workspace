//! Audio format conversion helpers shared between output drivers.
//!
//! The `oxideav` core audio model admits many sample formats (U8/S8/
//! S16/S24/S32/F32/F64 in interleaved or planar layouts) and decoders
//! emit whatever their native format is. Both the SDL2 and the
//! winit+sysaudio drivers feed the OS a single normalised f32 interleaved
//! stream, so the conversion + resampling + up/down-mix logic lives
//! here once.
//!
//! Stream-level shape (sample format + channel count) used to live on
//! every `AudioFrame`; the slim moved them onto the stream's
//! `CodecParameters`. Drivers cache them once at stream open (via the
//! engine's `set_source_audio_params` setter) and pass them in
//! explicitly to every helper here.

use oxideav_core::{AudioFrame, SampleFormat};

/// Reconcile the player's cached `SampleFormat` against what the frame's
/// byte buffer actually contains. The slim refactor moved sample format
/// from per-frame onto `CodecParameters`, but most demuxers (MP4 / MKV /
/// …) don't pin `sample_format` in the audio stream params — they just
/// know it's "AAC audio", not "AAC outputting S16". The driver then
/// keeps its constructor default (F32) and wrong-strides into a buffer
/// half the expected size. This helper inspects the actual buffer and
/// returns a SampleFormat whose stride fits, preserving the cached
/// format's numeric family when the byte width changes. For multichannel
/// frames, the number of planes distinguishes packed and planar storage.
pub fn reconcile_format(frame: &AudioFrame, cached: SampleFormat, channels: u16) -> SampleFormat {
    let in_ch = channels.max(1) as usize;
    let n = frame.samples as usize;
    if n == 0 || frame.data.is_empty() || frame.data[0].is_empty() {
        return cached;
    }
    let planar = match frame.data.len() {
        1 if in_ch > 1 && frame.data[0].len() >= n * in_ch * cached.bytes_per_sample() => false,
        planes if planes == in_ch && in_ch > 1 => true,
        _ => cached.is_planar(),
    };
    let plane_bytes = if planar {
        frame.data[0].len()
    } else {
        frame.data[0].len() / in_ch
    };
    let width = (plane_bytes / n).clamp(1, cached.bytes_per_sample());
    if planar == cached.is_planar() && width == cached.bytes_per_sample() {
        return cached;
    }
    pick_format(width, planar, cached.is_float()).unwrap_or(cached)
}

fn pick_format(bps: usize, planar: bool, prefer_float: bool) -> Option<SampleFormat> {
    Some(match (bps, planar, prefer_float) {
        (1, false, _) => SampleFormat::U8,
        (1, true, _) => SampleFormat::U8P,
        (2, false, _) => SampleFormat::S16,
        (2, true, _) => SampleFormat::S16P,
        (3, false, _) => SampleFormat::S24,
        (4, false, true) => SampleFormat::F32,
        (4, false, false) => SampleFormat::S32,
        (4, true, true) => SampleFormat::F32P,
        (4, true, false) => SampleFormat::S32P,
        (8, false, _) => SampleFormat::F64,
        (8, true, _) => SampleFormat::F64P,
        _ => return None,
    })
}

/// Decode one (channel, sample-index) value from an [`AudioFrame`] as
/// f32 in `[-1.0, 1.0]`. Handles every interleaved + planar variant of
/// [`SampleFormat`].
///
/// `format` and `channels` are stream-level (off `CodecParameters`) —
/// the frame itself no longer carries them. Callers should pass a
/// format that has been run through [`reconcile_format`] first so a
/// stale demuxer-side default (e.g. F32) doesn't over-stride into a
/// shorter S16 buffer.
///
/// Out-of-bounds reads return `0.0` rather than panicking — the audio
/// thread shouldn't take down the whole player on a single malformed
/// frame.
///
/// Pulled out of `to_f32_interleaved` so the surround-aware routing
/// module can reuse the per-sample decoder without going through the
/// implicit channel-count adjustment.
pub fn sample_to_f32(
    frame: &AudioFrame,
    format: SampleFormat,
    channels: u16,
    ch: usize,
    i: usize,
) -> f32 {
    let in_ch = channels.max(1) as usize;
    let buf = match format.is_planar() {
        true => frame.data.get(ch),
        false => frame.data.first(),
    };
    let Some(buf) = buf else { return 0.0 };
    let read = |off: usize, len: usize| -> Option<&[u8]> { buf.get(off..off + len) };
    match format {
        SampleFormat::U8 => {
            let Some(s) = read(i * in_ch + ch, 1) else {
                return 0.0;
            };
            (s[0] as f32 - 128.0) / 128.0
        }
        SampleFormat::S8 => {
            let Some(s) = read(i * in_ch + ch, 1) else {
                return 0.0;
            };
            (s[0] as i8) as f32 / 128.0
        }
        SampleFormat::S16 => {
            let Some(s) = read((i * in_ch + ch) * 2, 2) else {
                return 0.0;
            };
            i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0
        }
        SampleFormat::S24 => {
            let Some(s) = read((i * in_ch + ch) * 3, 3) else {
                return 0.0;
            };
            let mut v = (s[0] as i32) | ((s[1] as i32) << 8) | ((s[2] as i32) << 16);
            if v & 0x80_0000 != 0 {
                v |= !0xFF_FFFF;
            }
            v as f32 / 8_388_608.0
        }
        SampleFormat::S32 => {
            let Some(s) = read((i * in_ch + ch) * 4, 4) else {
                return 0.0;
            };
            i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0
        }
        SampleFormat::F32 => {
            let Some(s) = read((i * in_ch + ch) * 4, 4) else {
                return 0.0;
            };
            f32::from_le_bytes([s[0], s[1], s[2], s[3]])
        }
        SampleFormat::F64 => {
            let Some(s) = read((i * in_ch + ch) * 8, 8) else {
                return 0.0;
            };
            f64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]) as f32
        }
        SampleFormat::U8P => {
            let Some(s) = read(i, 1) else { return 0.0 };
            (s[0] as f32 - 128.0) / 128.0
        }
        SampleFormat::S16P => {
            let Some(s) = read(i * 2, 2) else { return 0.0 };
            i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0
        }
        SampleFormat::S32P => {
            let Some(s) = read(i * 4, 4) else { return 0.0 };
            i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0
        }
        SampleFormat::F32P => {
            let Some(s) = read(i * 4, 4) else { return 0.0 };
            f32::from_le_bytes([s[0], s[1], s[2], s[3]])
        }
        SampleFormat::F64P => {
            let Some(s) = read(i * 8, 8) else { return 0.0 };
            f64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]) as f32
        }
        // SampleFormat is `#[non_exhaustive]` (oxideav-core); future variants
        // need their own arm. Decode silence rather than panic so an unknown
        // input format degrades gracefully on the realtime audio path.
        _ => 0.0,
    }
}

/// Convert any [`AudioFrame`] payload to f32 interleaved at
/// `out_channels` (1 = mono, 2 = stereo). `src_format` and
/// `src_channels` describe the upstream stream's shape (off
/// `CodecParameters`, no longer per-frame). Mono destination averages
/// input channels; stereo destination duplicates mono or picks the
/// first two channels verbatim.
///
/// **Note:** for surround-aware downmix (LoRo / LtRt / Binaural)
/// callers should go through `audio_routing::apply_routing` instead.
/// This function remains the simple count-adjusting fallback used by
/// the SDL2 audio engine.
pub fn to_f32_interleaved(
    frame: &AudioFrame,
    src_format: SampleFormat,
    src_channels: u16,
    out_channels: u16,
) -> Vec<f32> {
    let in_ch = src_channels.max(1) as usize;
    let n = frame.samples as usize;
    let out_ch = out_channels.max(1) as usize;
    let format = reconcile_format(frame, src_format, src_channels);
    // Select the decoder once per buffer in the common passthrough case.
    // Keep the checked per-sample path for truncated planes and mixing.
    if in_ch == out_ch
        && !format.is_planar()
        && let Some(data) = frame
            .data
            .first()
            .and_then(|buf| buf.get(..n * in_ch * format.bytes_per_sample()))
    {
        match format {
            SampleFormat::F32 => {
                return data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(f32::from_le_bytes)
                    .collect();
            }
            SampleFormat::S16 => {
                return data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&b| i16::from_le_bytes(b) as f32 / 32768.0)
                    .collect();
            }
            SampleFormat::S32 => {
                return data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&b| i32::from_le_bytes(b) as f32 / 2_147_483_648.0)
                    .collect();
            }
            _ => {}
        }
    }
    let mut out = Vec::with_capacity(n * out_ch);

    // Up/down-mix by duplicating or averaging channels.
    for i in 0..n {
        for oc in 0..out_ch {
            let src_ch = if in_ch == 1 {
                0
            } else if out_ch == 1 {
                // Mono: average input channels.
                let mut acc = 0.0f32;
                for ic in 0..in_ch {
                    acc += sample_to_f32(frame, format, src_channels, ic, i);
                }
                out.push(acc / in_ch as f32);
                continue;
            } else {
                oc.min(in_ch - 1)
            };
            out.push(sample_to_f32(frame, format, src_channels, src_ch, i));
        }
    }
    out
}

/// Streaming linear interpolation for playback. Each incoming sample
/// closes one interval. The first interval extends the first sample
/// backwards, so no lookahead or final drain is required.
#[derive(Default)]
pub struct LinearResampler {
    shape: Option<(u32, u32, usize)>,
    phase: u64,
    previous: Vec<f32>,
    output: Vec<f32>,
}

impl LinearResampler {
    pub fn reset(&mut self) {
        self.shape = None;
        self.phase = 0;
        self.previous.clear();
    }

    /// Borrow the input at native rate, or reuse the scratch buffer.
    /// The caller may apply gain in place without changing the history.
    pub fn process<'a>(
        &'a mut self,
        src: &'a mut [f32],
        src_rate: u32,
        dst_rate: u32,
        channels: usize,
    ) -> &'a mut [f32] {
        let shape = Some((src_rate, dst_rate, channels));
        if self.shape != shape {
            self.reset();
            self.shape = shape;
        }
        if channels == 0 || src_rate == 0 || dst_rate == 0 || src.len() < channels {
            return &mut [];
        }
        let frames = src.len() / channels;
        if src_rate == dst_rate {
            return &mut src[..frames * channels];
        }
        let (step, interval) = (u64::from(src_rate), u64::from(dst_rate));
        self.output.clear();
        let count = (frames as u64 * interval + self.phase) / step;
        self.output.reserve(count as usize * channels);
        let mut prev = if self.previous.is_empty() {
            &src[..channels]
        } else {
            &self.previous[..]
        };
        for current in src.chunks_exact(channels) {
            // After n input frames we have emitted floor(n * dst / src)
            // frames. Carry the remainder across packet boundaries.
            self.phase += interval;
            while self.phase >= step {
                self.phase -= step;
                if self.phase == 0 {
                    self.output.extend_from_slice(current);
                } else {
                    let fraction = (interval - self.phase) as f32 / interval as f32;
                    for (&a, &b) in prev.iter().zip(current) {
                        self.output.push(a + (b - a) * fraction);
                    }
                }
            }
            prev = current;
        }
        self.previous.clear();
        self.previous
            .extend_from_slice(&src[(frames - 1) * channels..frames * channels]);
        &mut self.output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s16_stereo_frame(samples: usize) -> AudioFrame {
        // 1024 stereo S16 samples = 4096 bytes — the AAC default-mismatch case.
        let mut data = vec![0u8; samples * 2 * 2];
        for i in 0..samples {
            let v = (i as i16).to_le_bytes();
            data[i * 4..i * 4 + 2].copy_from_slice(&v);
            data[i * 4 + 2..i * 4 + 4].copy_from_slice(&v);
        }
        AudioFrame {
            samples: samples as u32,
            pts: Some(0),
            data: vec![data],
        }
    }

    #[test]
    fn reconcile_downgrades_f32_default_to_s16_when_buffer_is_half_size() {
        // Demuxer left sample_format unpinned → driver default F32. AAC
        // emits S16 → buffer is 4096 bytes for 1024 stereo samples.
        let frame = s16_stereo_frame(1024);
        let actual = reconcile_format(&frame, SampleFormat::F32, 2);
        assert_eq!(actual, SampleFormat::S16);
    }

    #[test]
    fn reconcile_keeps_format_when_buffer_already_fits() {
        let frame = s16_stereo_frame(1024);
        // S16 is already correct — must not be downgraded.
        assert_eq!(
            reconcile_format(&frame, SampleFormat::S16, 2),
            SampleFormat::S16
        );
    }

    #[test]
    fn to_f32_interleaved_does_not_panic_on_aac_style_default_mismatch() {
        // Regression test for the panic at audio_convert.rs:74 reading
        // `frame.data[0][4096]` against a 4096-byte buffer when the
        // cached SampleFormat (F32) over-strided into an actual-S16
        // payload.
        let frame = s16_stereo_frame(1024);
        let out = to_f32_interleaved(&frame, SampleFormat::F32, 2, 2);
        assert_eq!(out.len(), 1024 * 2);
    }

    #[test]
    fn sample_to_f32_returns_silence_on_out_of_range_index() {
        let frame = s16_stereo_frame(8);
        // i past end → must not panic; returns 0.0.
        assert_eq!(sample_to_f32(&frame, SampleFormat::S16, 2, 0, 999), 0.0);
    }
    #[test]
    fn packed_pcm_matches_individual_sample_reads_ignoring_padding() {
        for format in [SampleFormat::S16, SampleFormat::S32, SampleFormat::F32] {
            let mut data = Vec::new();
            for v in -127..=127i32 {
                match format {
                    SampleFormat::S16 => data.extend((v as i16 * 256).to_le_bytes()),
                    SampleFormat::S32 => data.extend((v * 16_777_216).to_le_bytes()),
                    _ => data.extend((v as f32 / 128.0).to_le_bytes()),
                }
            }
            data.extend([23u8; 16]);
            let frame = AudioFrame {
                samples: 85,
                pts: None,
                data: vec![data],
            };
            let reference: Vec<_> = (0..255)
                .map(|i| sample_to_f32(&frame, format, 3, i % 3, i / 3))
                .collect();
            assert_eq!(to_f32_interleaved(&frame, format, 3, 3), reference);
        }
    }

    #[test]
    fn plane_count_corrects_stale_format_hints() {
        let planar = AudioFrame {
            samples: 2,
            pts: None,
            data: vec![
                [0.25f32, 0.75]
                    .into_iter()
                    .flat_map(f32::to_le_bytes)
                    .collect(),
                [-0.5f32, -1.0]
                    .into_iter()
                    .flat_map(f32::to_le_bytes)
                    .collect(),
            ],
        };
        assert_eq!(
            to_f32_interleaved(&planar, SampleFormat::F32, 2, 2),
            [0.25, -0.5, 0.75, -1.0]
        );
        let packed = s16_stereo_frame(3);
        assert_eq!(
            to_f32_interleaved(&packed, SampleFormat::S16P, 2, 2),
            to_f32_interleaved(&packed, SampleFormat::S16, 2, 2)
        );
        let short = AudioFrame {
            samples: 2,
            pts: None,
            data: vec![vec![0, 64, 0, 128], vec![0, 32]],
        };
        assert_eq!(
            to_f32_interleaved(&short, SampleFormat::F32, 2, 2),
            [0.5, 0.25, -1.0, 0.0]
        );
    }

    #[test]
    fn resampling_is_independent_of_packet_boundaries() {
        for (src, dst) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (8_000, 48_000),
            (48_000, 8_000),
        ] {
            for ch in [1, 2, 6] {
                let mut samples: Vec<_> =
                    (0..4103 * ch).map(|v| (v % 251) as f32 / 251.0).collect();
                let reference = LinearResampler::default()
                    .process(&mut samples, src, dst, ch)
                    .to_vec();
                assert_eq!(reference.len(), 4103 * dst as usize / src as usize * ch);
                for size in [1, 31, 1024] {
                    let mut converter = LinearResampler::default();
                    let mut actual = Vec::new();
                    for chunk in samples.chunks_mut(size * ch) {
                        actual.extend_from_slice(converter.process(chunk, src, dst, ch));
                        assert!(converter.process(&mut [], src, dst, ch).is_empty());
                    }
                    assert_eq!(actual.len(), reference.len());
                    assert!(
                        actual == reference,
                        "{src} to {dst}, {ch} channels, packets of {size}"
                    );
                }
            }
        }
    }

    #[test]
    fn interpolation_continues_across_packets_until_seek_or_rate_change() {
        let mut r = LinearResampler::default();
        assert_eq!(r.process(&mut [0.0, 1.0], 2, 3, 2), [0.0, 1.0]);
        let mut packet = [0.75, -0.5];
        let mixed = r.process(&mut packet, 2, 3, 2);
        assert_eq!(mixed, [0.25, 0.5, 0.75, -0.5]);
        mixed.fill(0.0);
        assert_eq!(r.process(&mut [0.0, 1.0], 2, 3, 2), [0.25, 0.5]);
        r.reset();
        assert_eq!(r.process(&mut [0.75, -0.5], 2, 3, 2), [0.75, -0.5]);
        assert_eq!(r.process(&mut [0.0, 0.5], 2, 2, 2), [0.0, 0.5]);
        assert_eq!(r.process(&mut [1.0, 1.0], 2, 3, 2), [1.0, 1.0]);
        assert_eq!(r.process(&mut [0.5], 2, 3, 1), [0.5]);
        for (src, dst, ch) in [(0, 3, 1), (2, 0, 1), (2, 3, 0), (2, 3, 2)] {
            assert!(r.process(&mut [0.5], src, dst, ch).is_empty());
        }
    }

    #[test]
    fn many_aac_packets_keep_the_device_clock_in_sync() {
        let mut r = LinearResampler::default();
        let mut count = 0;
        for _ in 0..4410 {
            count += r.process(&mut [0.0; 1024], 44_100, 48_000, 1).len();
        }
        assert_eq!(count, 4800 * 1024);
    }
}
