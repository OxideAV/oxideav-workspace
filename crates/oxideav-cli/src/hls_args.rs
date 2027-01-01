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
