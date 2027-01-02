//! HLS selection shared by the converter and player.
use oxideav_hls::{HlsOptions, Resolution, select::VariantSelector};

#[derive(clap::Args)]
pub struct HlsArgs {
    /// Prefer a zero-based variant in playlist order. Fall back to automatic
    /// selection if the variant is missing or its codecs are unavailable.
    #[arg(long, global = true, help_heading = "HLS inputs", value_name = "INDEX", conflicts_with_all = ["hls_max_bandwidth", "hls_max_resolution"])]
    hls_variant: Option<usize>,

    /// Prefer variants at or below this peak bitrate, in bits per second.
    #[arg(long, global = true, help_heading = "HLS inputs", value_name = "BPS", value_parser = clap::value_parser!(u64).range(1..))]
    hls_max_bandwidth: Option<u64>,

    /// Prefer variants within these dimensions. Unknown resolutions qualify.
    #[arg(long, global = true, help_heading = "HLS inputs", value_name = "WIDTHxHEIGHT", value_parser = resolution)]
    hls_max_resolution: Option<Resolution>,

    /// Preferred audio languages in order, e.g. ja,en-GB. Repeatable.
    #[arg(long, global = true, help_heading = "HLS inputs", value_name = "TAG", value_delimiter = ',', value_parser = language)]
    hls_audio_language: Vec<String>,

    /// Apply EXT-X-START to completed playlists, too.
    #[arg(long, global = true, help_heading = "HLS inputs")]
    hls_honor_start: bool,

    /// Number of HLS segments to fetch ahead per track (0 disables
    /// prefetch). Defaults to one segment during playback and long scans.
    /// Header-only probes always fetch on demand.
    #[arg(long, global = true, help_heading = "HLS inputs", value_name = "SEGMENTS", value_parser = clap::value_parser!(u8).range(0..=32))]
    pub(super) hls_read_ahead: Option<u8>,

    /// Stop waiting after this many seconds without a live playlist update.
    #[arg(long, global = true, help_heading = "HLS inputs", value_name = "SECONDS", default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..))]
    hls_live_timeout: u32,
}

impl HlsArgs {
    pub fn options(&self) -> HlsOptions {
        let selector = VariantSelector::new()
            .with_max_resolution(self.hls_max_resolution)
            .with_max_bandwidth(self.hls_max_bandwidth)
            .with_manual(self.hls_variant);
        HlsOptions::new()
            .with_selector(selector)
            .with_languages(self.hls_audio_language.clone())
            .with_honor_start(self.hls_honor_start)
            .with_read_ahead_segments(usize::from(self.hls_read_ahead.unwrap_or(1)))
            .with_live_stall_timeout(std::time::Duration::from_secs(self.hls_live_timeout.into()))
    }
}

fn resolution(raw: &str) -> Result<Resolution, &'static str> {
    let dim = |s: &str| s.parse::<u64>().ok().filter(|&v| v > 0);
    raw.split_once(['x', 'X'])
        .and_then(|(w, h)| Some(Resolution::new(dim(w)?, dim(h)?)))
        .ok_or("expected positive dimensions such as 1280x720")
}

pub fn language(raw: &str) -> Result<String, &'static str> {
    let tag = raw.trim();
    if tag.split('-').enumerate().all(|(i, s)| {
        (1..=8).contains(&s.len())
            && s.bytes()
                .all(|c| c.is_ascii_alphabetic() || (i != 0 && c.is_ascii_digit()))
    }) {
        Ok(tag.to_owned())
    } else {
        Err("expected a language tag such as ja or en-GB")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Args {
        #[command(flatten)]
        hls: HlsArgs,
    }

    #[test]
    fn scheduling_controls_apply_to_streams() {
        let defaults = Args::try_parse_from(["tool"]).unwrap().hls.options();
        assert_eq!(
            defaults.read_ahead_segments,
            HlsOptions::new().read_ahead_segments
        );
        assert_eq!(
            defaults.live_stall_timeout,
            HlsOptions::new().live_stall_timeout
        );
        for n in [0, 4, 32] {
            let args = Args::try_parse_from([
                "tool",
                "--hls-read-ahead",
                &n.to_string(),
                "--hls-live-timeout",
                "7",
            ])
            .unwrap();
            assert_eq!(args.hls.options().read_ahead_segments, n);
            assert_eq!(args.hls.options().live_stall_timeout.as_secs(), 7);
        }
        assert!(Args::try_parse_from(["tool", "--hls-live-timeout", "0"]).is_err());
        assert!(Args::try_parse_from(["tool", "--hls-read-ahead", "33"]).is_err());
    }

    #[test]
    fn defaults_and_ordered_preferences() {
        let defaults = Args::try_parse_from(["tool"]).unwrap().hls.options();
        assert_eq!(defaults.selector, VariantSelector::new());
        assert!(defaults.languages.is_empty());
        assert!(!defaults.honor_start && !defaults.adaptive);
        let options = Args::try_parse_from([
            "tool",
            "--hls-max-resolution",
            "1280X720",
            "--hls-max-bandwidth",
            "3000000",
            "--hls-honor-start",
            "--hls-audio-language",
            "ja,zh-Hant",
            "--hls-audio-language",
            "es-419",
        ])
        .unwrap()
        .hls
        .options();
        assert_eq!(options.languages, ["ja", "zh-Hant", "es-419"]);
        assert_eq!(
            options.selector.max_resolution,
            Some(Resolution::new(1280, 720))
        );
        assert_eq!(options.selector.max_bandwidth, Some(3_000_000));
        assert!(options.honor_start);
    }

    #[test]
    fn reject_conflicting_and_malformed_choices() {
        for args in [
            &["--hls-max-resolution", "0x720"][..],
            &["--hls-max-resolution", "1080p"],
            &["--hls-max-bandwidth", "0"],
            &["--hls-audio-language", "en,,de"],
            &["--hls-audio-language", "pt_BR"],
            &["--hls-variant", "1", "--hls-max-bandwidth", "1000"],
        ] {
            assert!(
                Args::try_parse_from(std::iter::once("tool").chain(args.iter().copied())).is_err(),
                "{args:?}"
            );
        }
    }
}
