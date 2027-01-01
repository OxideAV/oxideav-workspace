//! Exercise the report as a client would, through real software codecs.

use serde_json::Value;
use std::process::{Command, Output};

fn bench(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oxideav"))
        .args(["--no-hwaccel", "--threads", "1", "bench", "--json"])
        .args(args)
        .output()
        .unwrap()
}

fn report(args: &[&str]) -> Value {
    let output = bench(args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["options"]["threads"], 1);
    assert_eq!(json["options"]["no_hwaccel"], true);
    assert!(json["system"]["os"].is_string());
    let rows = json["results"].as_array().unwrap();
    assert!(!rows.is_empty());
    for row in rows {
        assert_eq!(row["hardware"], false);
        assert!(row["error"].is_null(), "{row}");
        assert!(row["frames"].as_u64().unwrap() > 0);
        let dt = row["elapsed_secs"].as_f64().unwrap();
        assert!(dt > 0.0);
        for (measure, total) in [("realtime", "media_secs"), ("fps", "frames")] {
            let ratio = row[measure].as_f64().unwrap() * dt / row[total].as_f64().unwrap();
            assert!((ratio - 1.0).abs() < 1e-10, "{row}");
        }
    }
    json
}

#[test]
fn rgb_gradient_roundtrips_odd_png_dimensions() {
    let json = report(&[
        "png",
        "--pixel-format",
        "rgb24",
        "--width",
        "49",
        "--height",
        "35",
        "--fps",
        "30000/1001",
        "--prep-frames",
        "2",
        "--duration",
        "0.005",
    ]);
    assert_eq!(json["options"]["pixel_format"], "rgb24");
    for side in ["encode", "decode"] {
        let row = json["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["side"] == side)
            .unwrap();
        assert_eq!(row["width"], 49);
        assert_eq!(row["height"], 35);
        let frame_time = row["media_secs"].as_f64().unwrap() / row["frames"].as_f64().unwrap();
        assert!((frame_time - 1001.0 / 30000.0).abs() < 1e-10);
    }
}

#[test]
fn flac_uses_decoded_samples_for_realtime() {
    let json = report(&[
        "flac",
        "--sample-format",
        "s16",
        "--sample-rate",
        "44100",
        "--channels",
        "1",
        "--side",
        "decode",
        "--prep-frames",
        "3",
        "--duration",
        "0.01",
    ]);
    let row = &json["results"][0];
    assert_eq!(row["side"], "decode");
    assert_eq!(row["media_type"], "audio");
    assert!(row["width"].is_null());
    // The encoder drains the entire three-frame prep signal as one block.
    let samples = row["media_secs"].as_f64().unwrap() * 44100.0 / row["frames"].as_f64().unwrap();
    assert!((samples - 3072.0).abs() < 1e-6, "{row}");
}

#[test]
fn invalid_settings_fail_before_timing() {
    for pair in [
        ["--channels", "0"],
        ["--sample-rate", "0"],
        ["--fps", "30/0"],
        ["--pixel-format", "missing"],
        ["--sample-format", "missing"],
        ["--duration", "inf"],
        ["--duration", "NaN"],
        ["--prep-frames", "0"],
    ] {
        let result = bench(&["png", pair[0], pair[1]]);
        assert!(!result.status.success(), "{pair:?}");
        assert!(result.stdout.is_empty(), "{pair:?}");
    }
}

#[test]
fn hevc_aliases_receive_video_parameters() {
    for id in ["h265", "hevc"] {
        let json = report(&[
            id,
            "--width",
            "64",
            "--height",
            "64",
            "--duration",
            "0.005",
            "--prep-frames",
            "2",
        ]);
        for row in json["results"].as_array().unwrap() {
            assert_eq!(row["media_type"], "video");
            assert_eq!(row["height"], 64);
        }
    }
}
