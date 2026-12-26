//! Keeping audio on its own timestamps.
//!
//! The device plays whatever it is given back to back, and the player's
//! clock counts what it played. That clock is the stream's time only if
//! every sample sits where its timestamp says: a track that starts late
//! needs silence in front of it, a hole needs silence in it, and what
//! comes twice — or belongs before the start, like the priming samples
//! of AAC — has to go.

use std::time::Duration;

use oxideav_core::{AudioFrame, SampleFormat, TimeBase};

/// Timestamps may be this far off while playing before anything is done
/// about it. Containers round them (to a whole millisecond in Matroska)
/// and some muxers jitter; patching samples in and out for that would be
/// heard, 40 ms of A/V offset is not seen.
pub const DRIFT_TOLERANCE: Duration = Duration::from_millis(40);

/// The same right after a start or a seek, where nothing has been heard
/// yet that a correction could tear: only the rounding is let through.
pub const START_TOLERANCE: Duration = Duration::from_millis(1);

/// A step of the timestamps past this is a new timeline (a splice, a
/// reset counter), not a hole to sit through or a duplicate to drop.
pub const JUMP: Duration = Duration::from_secs(10);

/// Tells when each frame a decoder returns starts.
///
/// Its timestamp does, if the decoder passes on the container's. Some
/// count samples of their own instead, from 0, whatever the stream's time
/// base is and again after every seek. The frames of such a decoder are
/// placed by counting as well, but from where the demuxer said it is.
#[derive(Default)]
pub struct FrameClock {
    /// Start of the next frame if it follows on.
    next: Option<f64>,
    /// Length of the audio before the first timestamp of all.
    untimed: f64,
    /// The last frame had no timestamp.
    bare: bool,
    /// The last timestamp, and the samples since.
    last: Option<(i64, i64)>,
    first_pts: Option<i64>,
    /// Where a seek has just landed.
    landed: Option<f64>,
    /// Timestamps in a row that do not fit the length of the audio.
    misfits: u32,
    /// Go by the count.
    counting: bool,
}

impl FrameClock {
    /// The next frame is the first one after a seek.
    pub fn seeked(&mut self, landed: Duration) {
        self.landed = Some(landed.as_secs_f64());
        self.next = self.landed;
        self.last = None;
    }

    /// When `af` starts, in seconds, if that can be told.
    pub fn start_of(&mut self, af: &AudioFrame, time_base: TimeBase, rate: u32) -> Option<f64> {
        let rate = f64::from(rate.max(1));
        let landed = self.landed.take();
        // Several frames from one packet may all carry its timestamp,
        // which is that of the first.
        let pts = af.pts.filter(|&pts| self.last.is_none_or(|l| l.0 != pts));
        if let Some(pts) = pts {
            if let Some((last, samples)) = self.last {
                let step = pts.saturating_sub(last);
                // (Milliseconds are rounded.)
                let fits = (time_base.seconds_of(step) - samples as f64 / rate).abs() < 0.0015;
                self.misfits = if fits { 0 } else { self.misfits + 1 };
                // A hole is one step that does not fit. A step by just
                // the number of samples is a count in the wrong unit.
                self.counting |= !fits && (step == samples || self.misfits > 16);
            } else if let Some(landed) = landed {
                // Back at the very first value: it starts all over.
                self.counting |=
                    self.first_pts == Some(pts) && landed > time_base.seconds_of(pts) + 0.5;
            }
            self.first_pts = self.first_pts.or(Some(pts));
        }
        let len = f64::from(af.samples) / rate;
        let start = match pts {
            Some(pts) if !self.counting => {
                let at = time_base.seconds_of(pts);
                let next = self.next.unwrap_or(self.untimed);
                // Ogg only has the position at which the last packet of a
                // page ends. Taken for its start it would open a hole.
                let is_end = self.bare && (at - next - len).abs() < len / 2.0;
                Some(if is_end { next } else { at })
            }
            _ => self.next,
        };
        match start {
            Some(start) => self.next = Some(start + len),
            None => self.untimed += len,
        }
        self.bare = pts.is_none();
        self.last = match (pts, self.last) {
            (Some(pts), _) => Some((pts, i64::from(af.samples))),
            (None, last) => last.map(|(pts, n)| (pts, n + i64::from(af.samples))),
        };
        start.filter(|s| s.is_finite())
    }
}

/// What to do with a frame, given where the audio queued so far ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fit {
    /// It follows on.
    Play,
    /// This much silence goes in front of it.
    Pad(Duration),
    /// This much of its start is already covered.
    Trim(Duration),
    /// All of it is.
    Drop,
    /// Its timestamps have nothing to do with the ones before.
    Jump,
}

/// Fit a frame covering `len` from `start` (seconds, possibly negative)
/// to a queue that ends at `end`.
pub fn fit(end: Duration, start: f64, len: Duration, tolerance: Duration) -> Fit {
    let gap = start - end.as_secs_f64();
    let size = Duration::try_from_secs_f64(gap.abs()).unwrap_or(Duration::MAX);
    if size <= tolerance {
        Fit::Play
    } else if size > JUMP {
        Fit::Jump
    } else if gap > 0.0 {
        Fit::Pad(size)
    } else if size >= len {
        Fit::Drop
    } else {
        Fit::Trim(size)
    }
}

/// Take `samples` off the start of `frame`. Its timestamp is left alone.
pub fn trim_start(frame: &mut AudioFrame, samples: u32) {
    let samples = samples.min(frame.samples);
    for plane in &mut frame.data {
        // Samples of one channel in a planar layout, of all of them in
        // an interleaved one: the plane's own size tells.
        let stride = plane.len() / frame.samples.max(1) as usize;
        plane.drain(..samples as usize * stride);
    }
    frame.samples -= samples;
}

/// `samples` of silence in the layout of `like`, a frame of `format`.
pub fn silence(like: &AudioFrame, format: Option<SampleFormat>, samples: u32) -> AudioFrame {
    let zero = match format {
        Some(SampleFormat::U8 | SampleFormat::U8P) => 0x80,
        _ => 0,
    };
    AudioFrame {
        samples,
        pts: None,
        data: like
            .data
            .iter()
            .map(|p| vec![zero; p.len() / like.samples.max(1) as usize * samples as usize])
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_frame_is_fitted_to_the_end_of_the_queue() {
        let at = |start| fit(1000 * MS, start, 20 * MS, DRIFT_TOLERANCE);
        assert_eq!(at(1.0), Fit::Play);
        assert_eq!(at(1.03), Fit::Play);
        assert_eq!(at(0.97), Fit::Play);
        assert_eq!(at(1.5), Fit::Pad(500 * MS));
        assert_eq!(at(0.5), Fit::Drop);
        assert_eq!(at(-0.5), Fit::Drop);
        assert_eq!(at(11.5), Fit::Jump);
        assert_eq!(at(f64::INFINITY), Fit::Jump);
        // Right after a start every sample counts.
        let first = |start| fit(1000 * MS, start, 20 * MS, START_TOLERANCE);
        assert_eq!(first(1.0004), Fit::Play);
        assert_eq!(first(0.985), Fit::Trim(15 * MS));
        assert_eq!(first(0.98), Fit::Drop);
        assert_eq!(first(1.005), Fit::Pad(5 * MS));
    }

    #[test]
    fn trimming_and_silence_follow_the_layout() {
        // Interleaved stereo S16, then planar stereo U8.
        let mut s16 = AudioFrame {
            samples: 3,
            pts: None,
            data: vec![(0..12).collect()],
        };
        trim_start(&mut s16, 1);
        assert_eq!((s16.samples, &s16.data), (2, &vec![(4..12).collect()]));
        let mut u8p = AudioFrame {
            samples: 3,
            pts: None,
            data: vec![vec![1, 2, 3], vec![4, 5, 6]],
        };
        let quiet = silence(&u8p, Some(SampleFormat::U8P), 2);
        assert_eq!((quiet.samples, quiet.data), (2, vec![vec![0x80; 2]; 2]));
        trim_start(&mut u8p, 5);
        assert_eq!((u8p.samples, u8p.data), (0, vec![vec![]; 2]));
        let quiet = silence(&s16, Some(SampleFormat::S16), 5);
        assert_eq!((quiet.samples, quiet.data), (5, vec![vec![0; 20]]));
    }
    fn starts(
        clock: &mut FrameClock,
        base: TimeBase,
        samples: u32,
        pts: impl IntoIterator<Item = Option<i64>>,
    ) -> Vec<i64> {
        pts.into_iter()
            .map(|pts| {
                let af = AudioFrame {
                    samples,
                    pts,
                    data: Vec::new(),
                };
                let at = clock.start_of(&af, base, 48_000).expect("a time");
                (at * 1000.0).round() as i64
            })
            .collect()
    }

    #[test]
    fn container_timestamps_are_taken_as_they_are() {
        // Rounded to milliseconds, with a hole of exactly one second.
        let mut clock = FrameClock::default();
        let ms = |from: i64| (0..20).map(move |n| Some(from + n * 64 / 3));
        let got = starts(&mut clock, TimeBase::MILLIS, 1024, ms(0).chain(ms(1_427)));
        assert_eq!((got[19], got[20], got[39]), (405, 1_427, 1_832));
        // And after a seek, also back to the start.
        clock.seeked(10_000 * MS);
        let got = starts(&mut clock, TimeBase::MILLIS, 1024, ms(9_980));
        assert_eq!(got[..2], [9_980, 10_001]);
        clock.seeked(Duration::ZERO);
        assert_eq!(starts(&mut clock, TimeBase::MILLIS, 1024, ms(0))[1], 21);
    }

    #[test]
    fn frames_of_one_packet_follow_each_other() {
        let mut clock = FrameClock::default();
        let pts = [Some(500), Some(500), None, Some(560), None];
        let got = starts(&mut clock, TimeBase::MILLIS, 960, pts);
        assert_eq!(got, [500, 520, 540, 560, 580]);
    }

    #[test]
    fn an_ogg_page_is_stamped_with_its_end() {
        let mut clock = FrameClock::default();
        let base = TimeBase::from_rate(48_000);
        let mut start = |pts| {
            let af = AudioFrame {
                samples: 4_800,
                pts,
                data: Vec::new(),
            };
            clock.start_of(&af, base, 48_000)
        };
        // Five frames of 100 ms to a page.
        for page in 1..4 {
            for frame in 1..=5 {
                let at = start((frame == 5).then_some(page * 24_000));
                let begin = ((page - 1) * 5 + frame - 1) as f64 / 10.0;
                // (Before the first timestamp nothing is known.)
                assert!(at.is_none_or(|at| (at - begin).abs() < 1e-9), "{at:?}");
                assert!(at.is_some() || (page, frame) < (1, 5));
            }
        }
    }

    #[test]
    fn a_decoder_that_counts_on_its_own_is_placed_by_the_demuxer() {
        // In samples, although the container has milliseconds.
        let mut clock = FrameClock::default();
        let count = || (0..5).map(|n| Some(n * 1_920));
        let got = starts(&mut clock, TimeBase::MILLIS, 1_920, count());
        assert_eq!(got, [0, 40, 80, 120, 160]);
        clock.seeked(7_000 * MS);
        let got = starts(&mut clock, TimeBase::MILLIS, 1_920, count());
        assert_eq!(got, [7_000, 7_040, 7_080, 7_120, 7_160]);
        // In the right unit, but from 0 again after a seek.
        let mut clock = FrameClock::default();
        let base = TimeBase::from_rate(48_000);
        assert_eq!(starts(&mut clock, base, 1_920, count())[4], 160);
        clock.seeked(7_000 * MS);
        assert_eq!(starts(&mut clock, base, 1_920, count())[4], 7_160);
    }

    #[test]
    fn timestamps_that_never_fit_are_not_followed_for_long() {
        let mut clock = FrameClock::default();
        let pts = (0..100).map(|n| Some(n * 30));
        let got = starts(&mut clock, TimeBase::MILLIS, 960, pts);
        assert!(got[99] - got[89] == 200, "{got:?}");
    }
}
