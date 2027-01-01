//! Plain-text sidecar subtitles. The presentation clock already accounts
//! for seeking, pause and the input's non-zero starting timestamp.

use std::{
    collections::BTreeSet,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use oxideav_core::{Error, Result};
use oxideav_subtitle::{ass_script, ir, sami, srt, ttml, webvtt};

#[derive(Default)]
pub struct Subtitles {
    labels: Vec<Arc<str>>,
    // Time, entering/leaving, cue index. End events precede starts.
    changes: Vec<(i64, bool, usize)>,
    initial_ms: i64,
    delay_ms: i64,
    last_adjustment: Option<Instant>,
    hidden: bool,
    next: usize,
    active: BTreeSet<usize>,
    visible: Option<Arc<str>>,
}

impl Subtitles {
    pub fn load(path: &Path, delay_ms: i64) -> Result<Self> {
        let extension = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let bytes = std::fs::read(path)
            .map_err(|e| Error::other(format!("subtitles {}: {e}", path.display())))?;
        Self::parse(extension, &bytes, delay_ms)
            .map_err(|e| Error::invalid(format!("subtitles {}: {e}", path.display())))
    }

    fn parse(extension: &str, bytes: &[u8], delay_ms: i64) -> Result<Self> {
        let mut track = match extension.to_ascii_lowercase().as_str() {
            "srt" => srt::parse(bytes)?,
            "vtt" | "webvtt" => webvtt::parse(bytes)?,
            "ass" | "ssa" => ass_script::parse(bytes),
            "ttml" | "dfxp" => ttml::parse(bytes)?,
            "smi" | "sami" => sami::parse(bytes)?,
            _ => {
                return Err(Error::unsupported(
                    "expected SRT, WebVTT, ASS/SSA, TTML or SAMI",
                ));
            }
        };
        track.cues.sort_by_key(|cue| cue.start_us);
        let mut subs = Self {
            initial_ms: delay_ms,
            delay_ms,
            ..Self::default()
        };
        for cue in track.cues {
            let label = ir::plain_text(&cue.segments);
            if cue.end_us <= cue.start_us || label.trim().is_empty() {
                continue;
            }
            let id = subs.labels.len();
            subs.labels.push(Arc::from(label.trim()));
            subs.changes.push((cue.start_us, true, id));
            subs.changes.push((cue.end_us, false, id));
        }
        if subs.labels.is_empty() {
            return Err(Error::invalid("no timed text cues"));
        }
        subs.changes.sort_unstable();
        Ok(subs)
    }

    pub fn enabled(&self) -> bool {
        !self.hidden
    }

    pub fn toggle(&mut self) {
        self.hidden = !self.hidden;
    }

    /// A positive delta moves the cue later. Reset to the original
    /// command-line offset without disturbing playback or visibility.
    pub fn adjust_delay(&mut self, delta_ms: Option<i64>) {
        self.delay_ms = match delta_ms {
            Some(delta) => self.delay_ms.saturating_add(delta),
            None => self.initial_ms,
        };
        self.last_adjustment = Some(Instant::now());
    }

    /// Use wall time for feedback so it also disappears when paused.
    pub fn delay_feedback(&self) -> Option<i64> {
        self.last_adjustment
            .filter(|t| t.elapsed() < Duration::from_secs(2))
            .map(|_| self.delay_ms)
    }

    /// Walk only the boundaries crossed, in either direction. Reuse
    /// the current text on all ticks within a stable set of cues.
    pub fn at(&mut self, position: Duration) -> Option<Arc<str>> {
        if self.hidden {
            return None;
        }
        let t = i64::try_from(position.as_micros())
            .unwrap_or(i64::MAX)
            .saturating_sub(self.delay_ms.saturating_mul(1000));
        let before = self.next;
        while self.next > 0 && self.changes[self.next - 1].0 > t {
            self.next -= 1;
            self.cross(self.next, false);
        }
        while self.next < self.changes.len() && self.changes[self.next].0 <= t {
            self.cross(self.next, true);
            self.next += 1;
        }
        if self.next != before {
            self.visible = match self.active.len() {
                0 => None,
                1 => Some(self.labels[*self.active.first().unwrap()].clone()),
                _ => {
                    let mut label = String::new();
                    for &id in &self.active {
                        if !label.is_empty() {
                            label.push('\n');
                        }
                        label.push_str(&self.labels[id]);
                    }
                    Some(Arc::from(label))
                }
            };
        }
        self.visible.clone()
    }

    fn cross(&mut self, index: usize, forwards: bool) {
        let (_, entering, id) = self.changes[index];
        if entering == forwards {
            self.active.insert(id);
        } else {
            self.active.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration as D;

    #[test]
    fn overlapping_cues_follow_both_directions_and_reuse_the_display_text() {
        let mut s = Subtitles::parse("SRT", b"1\n00:00:01,000 --> 00:00:03,000\n<i>One</i>\ntwo\n\n2\n00:00:02,000 --> 00:00:04,000\nThree\n\n3\n00:00:04,000 --> 00:00:05,000\nFour\n", 250).unwrap();
        assert_eq!(s.at(D::from_millis(1249)), None);
        assert_eq!(s.at(D::from_millis(1250)).as_deref(), Some("One\ntwo"));
        let a = s.at(D::from_millis(2250)).unwrap();
        assert_eq!(&*a, "One\ntwo\nThree");
        assert!(Arc::ptr_eq(&a, &s.at(D::from_millis(2501)).unwrap()));
        s.toggle();
        assert_eq!(s.at(D::from_millis(2501)), None);
        s.toggle();
        for (ms, expected) in [
            (3250, Some("Three")),
            (4250, Some("Four")),
            (5250, None),
            (4250, Some("Four")),
            (4249, Some("Three")),
            (3000, Some("One\ntwo\nThree")),
            (0, None),
        ] {
            assert_eq!(s.at(D::from_millis(ms)).as_deref(), expected);
        }
    }

    #[test]
    fn live_delay_updates_cross_cues_on_a_paused_frame() {
        let mut s =
            Subtitles::parse("vtt", b"WEBVTT\n\n00:00.500 --> 00:01.000\nOne\n", -150).unwrap();
        let time = D::from_millis(350);
        assert_eq!(s.at(time).as_deref(), Some("One"));
        assert_eq!(s.delay_feedback(), None);
        s.adjust_delay(Some(100));
        assert_eq!(s.delay_feedback(), Some(-50));
        assert_eq!(s.at(time), None);
        s.adjust_delay(Some(-200));
        assert_eq!(s.at(time).as_deref(), Some("One"));
        s.toggle();
        s.adjust_delay(None);
        assert_eq!(s.delay_feedback(), Some(-150));
        assert_eq!(s.at(time), None);
        s.toggle();
        assert_eq!(s.at(time).as_deref(), Some("One"));
        s.last_adjustment = Some(Instant::now() - D::from_secs(3));
        assert_eq!(s.delay_feedback(), None);
        s.adjust_delay(Some(i64::MIN));
        assert_eq!(s.at(time), None);
    }

    #[test]
    fn webvtt_can_start_early_and_ignores_voice_markup() {
        let mut s = Subtitles::parse(
            "vtt",
            b"WEBVTT\n\n00:00.500 --> 00:01.000\n<v Speaker>Hello</v>\n",
            -500,
        )
        .unwrap();
        assert_eq!(s.at(D::ZERO).as_deref(), Some("Hello"));
        assert_eq!(s.at(D::from_millis(500)), None);
    }

    #[test]
    fn ass_ignores_comments_and_strips_formatting() {
        let mut s = Subtitles::parse(
            "ass",
            br"[Events]
Comment: 0,0:00:00.00,0:00:10.00,Default,,0,0,0,,Ignore
Dialogue: 0,0:00:00.00,0:00:10.00,Default,,0,0,0,,{\i1}Read\Nthis
",
            0,
        )
        .unwrap();
        assert_eq!(s.at(D::ZERO).as_deref(), Some("Read\nthis"));
    }

    #[test]
    fn rejects_unknown_or_empty_tracks() {
        assert!(Subtitles::parse("unknown", b"", 0).is_err());
        assert!(Subtitles::parse("vtt", b"WEBVTT\n\n", 0).is_err());
        assert!(Subtitles::load(Path::new("missing-directory/no-cues.srt"), 0).is_err());
    }
}
