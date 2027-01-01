//! Codec benchmark options, progress and report formatting.

use oxideav::Registries;
use oxideav::core::{Error, MediaType, SampleFormat};
use oxideav::pipeline::bench::{
    BenchEvent, BenchOpts, BenchResult, BenchSide, Side, SystemInfo, run_bench_filtered_in,
    system_info,
};
use serde_json::json;

#[derive(clap::Args)]
pub(crate) struct BenchArgs {
    /// Codec id, e.g. h264 or flac. Use --all for every audio and video codec.
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    codec: Option<String>,
    /// Time all registered video and audio codecs.
    #[arg(long)]
    all: bool,
    /// Emit one JSON report on stdout. Progress still goes to stderr.
    #[arg(long)]
    json: bool,
    /// Wall-clock seconds per backend and side.
    #[arg(long, default_value_t = 3.0)]
    duration: f64,
    /// Source frames prepared before timing. Reduce for large images.
    #[arg(long, default_value_t = 500)]
    prep_frames: u32,
    /// Which operations to time.
    #[arg(long, default_value = "both", value_parser = ["decode", "encode", "both"])]
    side: String,
    /// Video width in pixels.
    #[arg(long, default_value_t = 1920)]
    width: u32,
    /// Video height in pixels.
    #[arg(long, default_value_t = 1080)]
    height: u32,
    /// Input pixel layout, e.g. rgb24, rgba, nv12 or yuv420p10le.
    #[arg(long, default_value = "yuv420p")]
    pixel_format: String,
    /// Video rate, as an integer or fraction such as 30000/1001.
    #[arg(long, default_value = "30", value_parser = frame_rate)]
    fps: (i32, i32),
    /// Target video bitrate in bits per second.
    #[arg(long, default_value_t = 5_000_000)]
    video_bitrate: u64,
    /// Audio sample rate in Hz.
    #[arg(long, default_value_t = 48_000)]
    sample_rate: u32,
    /// Audio channel count.
    #[arg(long, default_value_t = 2)]
    channels: u16,
    /// Input sample layout. Append p for planar audio where supported.
    #[arg(long, default_value = "f32", value_parser = ["u8","s8","s16","s24","s32","f32","f64","u8p","s16p","s32p","f32p","f64p"])]
    sample_format: String,
    /// Target audio bitrate in bits per second.
    #[arg(long, default_value_t = 128_000)]
    audio_bitrate: u64,
}

fn frame_rate(s: &str) -> Result<(i32, i32), String> {
    let (num, den) = s.split_once('/').unwrap_or((s, "1"));
    let positive = |value: &str| {
        value
            .parse::<i32>()
            .ok()
            .filter(|v| *v > 0)
            .ok_or_else(|| format!("expected a positive rate like 30 or 30000/1001, got {s}"))
    };
    Ok((positive(num)?, positive(den)?))
}

impl BenchArgs {
    fn options(&self) -> oxideav::core::Result<BenchOpts> {
        use SampleFormat::*;
        let sample_format = match self.sample_format.as_str() {
            "u8" => U8,
            "s8" => S8,
            "s16" => S16,
            "s24" => S24,
            "s32" => S32,
            "f32" => F32,
            "f64" => F64,
            "u8p" => U8P,
            "s16p" => S16P,
            "s32p" => S32P,
            "f32p" => F32P,
            "f64p" => F64P,
            _ => unreachable!(),
        };
        let opts = BenchOpts {
            prep_frames: self.prep_frames,
            bench_duration_secs: self.duration,
            width: self.width,
            height: self.height,
            pix_fmt: oxideav::pipeline::schema::parse_pixel_format(&self.pixel_format)?,
            fps_num: self.fps.0,
            fps_den: self.fps.1,
            bitrate_video: self.video_bitrate,
            sample_rate: self.sample_rate,
            channels: self.channels,
            sample_format,
            bitrate_audio: self.audio_bitrate,
            side: match self.side.as_str() {
                "decode" => Side::Decode,
                "encode" => Side::Encode,
                _ => Side::Both,
            },
        };
        opts.validate()?;
        Ok(opts)
    }

    pub(crate) fn run(
        &self,
        reg: &Registries,
        threads: usize,
        no_hardware: bool,
    ) -> oxideav::core::Result<()> {
        let opts = self.options()?;
        let budget = oxideav::pipeline::budget_from_threads(threads);
        let sys = system_info();
        if !self.json {
            self.header(&opts, &sys, budget.threads);
        }
        let mut rows = run_bench_filtered_in(
            &reg.codecs,
            self.codec.as_deref(),
            &opts,
            &budget,
            |imp| !no_hardware || !imp.caps.hardware_accelerated,
            progress,
        );
        if rows.is_empty() {
            return Err(Error::invalid(format!(
                "bench: no matching implementations for `{}`",
                self.codec.as_deref().unwrap_or("--all")
            )));
        }
        rows.sort_by(|a, b| {
            let rank = |m| match m {
                MediaType::Video => 0,
                MediaType::Audio => 1,
                _ => 2,
            };
            rank(a.media_type)
                .cmp(&rank(b.media_type))
                .then(a.codec_id.cmp(&b.codec_id))
                .then(a.priority.cmp(&b.priority))
                .then((a.side as i32).cmp(&(b.side as i32)))
        });
        if self.json {
            self.report(&sys, budget.threads, no_hardware, &rows);
        } else {
            summary(&rows);
        }
        Ok(())
    }

    fn report(&self, sys: &SystemInfo, threads: usize, no_hardware: bool, rows: &[BenchResult]) {
        let results = rows.iter().map(|r| json!({
            "codec": r.codec_id, "backend": r.backend, "side": r.side.to_string(),
            "media_type": match r.media_type { MediaType::Video => "video", MediaType::Audio => "audio", _ => "other" },
            "hardware": r.hw, "priority": r.priority,
            "device_index": r.device_index, "device_label": r.device_label,
            "width": r.width, "height": r.height, "frames": r.frames,
            "elapsed_secs": r.elapsed_secs, "media_secs": r.media_secs,
            "fps": r.fps, "realtime": r.realtime, "error": r.error,
        })).collect::<Vec<_>>();
        let report = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "system": {"os": sys.os, "cpu_brand": sys.cpu_brand, "cpu_cores": sys.cpu_cores, "hw_accel_engine": sys.hw_accel_engine},
            "options": {
                "threads": threads, "no_hwaccel": no_hardware, "side": self.side,
                "codec": self.codec, "all": self.all,
                "duration_secs": self.duration, "prep_frames": self.prep_frames,
                "width": self.width, "height": self.height, "pixel_format": self.pixel_format,
                "fps_num": self.fps.0, "fps_den": self.fps.1, "video_bitrate": self.video_bitrate,
                "channels": self.channels, "sample_rate": self.sample_rate, "sample_format": self.sample_format,
                "audio_bitrate": self.audio_bitrate,
            },
            "results": results
        });
        println!("{report}");
    }

    fn header(&self, opts: &BenchOpts, sys: &SystemInfo, threads: usize) {
        println!("System:");
        println!("  OS              : {}", sys.os);
        println!(
            "  CPU             : {} ({} core{})",
            sys.cpu_brand,
            sys.cpu_cores,
            if sys.cpu_cores == 1 { "" } else { "s" }
        );
        if let Some(hw) = &sys.hw_accel_engine {
            println!("  HW accel engine : {hw}");
        }
        println!();
        println!("Bench parameters:");
        println!("  prep frames     : {}", opts.prep_frames);
        println!("  bench duration  : {:.1} s/run", opts.bench_duration_secs);
        println!("  side            : {}", self.side);
        println!("  codec threads   : {}", threads);
        println!();
        println!("Video:");
        println!("  resolution      : {}×{}", opts.width, opts.height);
        println!("  pixel format    : {:?}", opts.pix_fmt);
        println!(
            "  framerate       : {} fps ({}/{})",
            opts.fps_num as f64 / opts.fps_den as f64,
            opts.fps_num,
            opts.fps_den
        );
        println!("  target bitrate  : {} kbit/s", opts.bitrate_video / 1000);
        println!();
        println!("Audio:");
        println!(
            "  sample rate     : {} Hz, {:?}, {} channel{}",
            opts.sample_rate,
            opts.sample_format,
            opts.channels,
            if opts.channels == 1 { "" } else { "s" }
        );
        println!("  target bitrate  : {} kbit/s", opts.bitrate_audio / 1000);
        println!();
    }
}

fn progress(event: BenchEvent) {
    match event {
        BenchEvent::CodecStart {
            codec_id,
            media_type,
            n_impls,
        } => {
            let kind = match media_type {
                MediaType::Video => "video",
                MediaType::Audio => "audio",
                _ => "other",
            };
            eprintln!(
                "[{kind}] {codec_id} ({n_impls} impl{})",
                if n_impls == 1 { "" } else { "s" }
            );
        }
        BenchEvent::PrepStart { .. } => {
            eprint!("  prep... ");
            let _ = std::io::Write::flush(&mut std::io::stderr());
        }
        BenchEvent::PrepDone {
            encoder_used,
            prep_packets,
            ..
        } => {
            if let Some(name) = encoder_used {
                eprintln!("done — {prep_packets} packets via {name}");
            } else {
                eprintln!("done");
            }
        }
        BenchEvent::PrepFailed { reason, .. } => {
            eprintln!("FAILED: {reason}");
        }
        BenchEvent::BenchStart {
            backend,
            side: bs,
            hw,
            priority,
            ..
        } => {
            let hw_tag = if hw { "✓ HW" } else { ". SW" };
            let side_tag = match bs {
                BenchSide::Decode => "decode",
                BenchSide::Encode => "encode",
            };
            eprint!("  {side_tag:<6} {backend:<22} {hw_tag} prio={priority}... ");
            let _ = std::io::Write::flush(&mut std::io::stderr());
        }
        BenchEvent::BenchDone { result } => match (result.fps, result.realtime) {
            (Some(fps), Some(rt)) => eprintln!("{fps:>10.1} fps  ({rt:>5.1}× realtime)"),
            _ => eprintln!(
                "FAIL: {}",
                result.error.as_deref().unwrap_or("unknown error")
            ),
        },
        BenchEvent::CodecDone { .. } => {
            eprintln!();
        }
    }
}

fn summary(results: &[BenchResult]) {
    println!("Summary:");
    let mut last_kind = None;
    let mut last_codec: Option<String> = None;
    for r in results {
        let kind = r.media_type;
        if Some(kind) != last_kind {
            println!();
            println!(
                "{} codecs:",
                match kind {
                    MediaType::Video => "Video",
                    MediaType::Audio => "Audio",
                    _ => "Other",
                }
            );
            println!(
                "  {:<14}   {:<22}   {:<6}  {:<3}  {:>10}  {:>8}",
                "Codec", "Backend", "Side", "HW", "fps", "realtime"
            );
            println!(
                "  {:─<14}   {:─<22}   {:─<6}  {:─<3}  {:─>10}  {:─>8}",
                "", "", "", "", "", ""
            );
            last_kind = Some(kind);
            last_codec = None;
        }
        let codec_cell = if last_codec.as_deref() == Some(&r.codec_id) {
            String::new()
        } else {
            last_codec = Some(r.codec_id.clone());
            r.codec_id.clone()
        };
        let side_str = match r.side {
            BenchSide::Decode => "decode",
            BenchSide::Encode => "encode",
        };
        let hw_str = if r.hw { "✓" } else { "." };
        let (fps_str, rt_str) = match (r.fps, r.realtime) {
            (Some(fps), Some(rt)) => (format!("{:.1}", fps), format!("{:.1}×", rt)),
            _ => (
                r.error.clone().unwrap_or_else(|| "—".into()),
                String::from("—"),
            ),
        };
        let mut details = String::new();
        if let (Some(w), Some(h)) = (r.width, r.height) {
            details.push_str(&format!("  {w}×{h}"));
        }
        if let Some(label) = &r.device_label {
            details.push_str(&format!("  {label}"));
        }
        println!(
            "  {:<14}   {:<22}   {:<6}  {:<3}  {:>10}  {:>8}{details}",
            codec_cell, r.backend, side_str, hw_str, fps_str, rt_str
        );
    }
}
