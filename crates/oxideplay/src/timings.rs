//! Playback timing for both interactive and line-oriented output.

use std::time::Duration;

/// Format a per-stream timing snapshot for the status line.
///
/// Output looks like `A +0.02 V +0.04 A-V +0.02 (dec +0.08, q=6)`:
///
/// * `A` — queued audio pts minus master-clock position. Positive
///   means audio is buffered ahead of playback (good).
/// * `V` — most recently presented video pts minus master. Positive
///   means the on-screen frame is ahead of the audio being played
///   (bad); negative means the frame is stale.
/// * `A-V` — direct audio/video sync error in seconds: the gap between
///   where audio playback actually is (master) and where the visible
///   frame is. Positive = audio ahead, video lagging; negative = video
///   ahead, audio lagging. Human perception tolerates roughly
///   ±40 ms before the mismatch starts being noticeable.
/// * `dec` — decoded-but-not-yet-presented video lookahead.
/// * `q=N` — frames waiting in the presentation queue.
pub fn format_drift(master: Duration, timings: &PlayerTimings) -> String {
    fn signed_secs(d: Duration, base: Duration) -> f64 {
        d.as_secs_f64() - base.as_secs_f64()
    }
    let mut out = String::new();
    out.push_str("A ");
    match timings.audio {
        Some(a) => out.push_str(&format!("{:+.2}", signed_secs(a, master))),
        None => out.push_str(" —  "),
    }
    out.push_str(" V ");
    match timings.video_presented {
        Some(v) => out.push_str(&format!("{:+.2}", signed_secs(v, master))),
        None => out.push_str(" —  "),
    }
    // A−V sync: master (audio playback) minus the on-screen video pts.
    // This is what users notice when lips / explosions / subtitles
    // drift apart. Only emitted when both streams exist.
    out.push_str(" A-V ");
    match timings.video_presented {
        Some(v) => out.push_str(&format!("{:+.3}", signed_secs(master, v))),
        None => out.push_str(" —   "),
    }
    if let Some(v) = timings.video_decoded {
        out.push_str(&format!(
            " (dec {:+.2}, q={})",
            signed_secs(v, master),
            timings.video_queue_len
        ));
    }
    out
}

/// Subset of `player::PlayerTimings` the TUI cares about. Kept here
/// to avoid a circular dependency with the player module at compile
/// time — main.rs converts.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlayerTimings {
    pub audio: Option<Duration>,
    pub video_decoded: Option<Duration>,
    pub video_presented: Option<Duration>,
    pub video_queue_len: usize,
}

/// Format a Duration as `MM:SS.cc`.
pub fn format_duration(d: Duration) -> String {
    let total = d.as_secs_f64();
    let m = (total / 60.0) as u64;
    let s = total - (m as f64) * 60.0;
    format!("{:02}:{:05.2}", m, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_duration_basic() {
        assert_eq!(format_duration(Duration::from_secs(0)), "00:00.00");
        assert_eq!(format_duration(Duration::from_secs(65)), "01:05.00");
        assert_eq!(format_duration(Duration::from_millis(12_340)), "00:12.34");
    }
}
