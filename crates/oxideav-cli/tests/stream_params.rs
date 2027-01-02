//! Mid-stream output-shape changes (`Frame::StreamParams`) through the
//! CLI: `probe --decode` lists them, `transcode` follows them — the
//! with and without `--codec-option` — and an encoder
//! that cannot follow fails the run with a typed error naming both
//! shapes. A change is never counted as a decoded frame.
//!
//! Fixtures: the spliced streams `oxideav-tests` keeps under
//! `tests/fixtures/stream_params/` (same umbrella repository; see the
//! `generate.sh` next to them).

mod common;

use common::*;

fn spliced(name: &str) -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../oxideav-tests/tests/fixtures/stream_params")
        .join(name)
        .to_str()
        .unwrap()
        .to_owned()
}

fn probe_decode(path: &str) -> String {
    let r = oxideav(&["--no-hwaccel", "probe", "--decode", path]);
    assert!(r.ok, "probe --decode {path}: {}", r.stderr);
    r.stdout
}

#[test]
fn probe_decode_lists_every_mid_stream_change() {
    for (name, summary, changes) in [
        (
            "h264_resize_64x48_96x64.h264",
            "Stream #0: 12 frames, 64x48 Yuv420P, 1 mid-stream shape change",
            &["from frame 6: 96x64 Yuv420P"][..],
        ),
        (
            "mp3_rate_44100_32000.mka",
            "Stream #0: 19 frames, 44100 Hz, 2 ch, S16P, 1 mid-stream shape change",
            &["from frame 11 (pts 287, 0.287s): 32000 Hz, 2 ch, S16P"][..],
        ),
        (
            "vp8_resize_64x48_96x64.webm",
            "Stream #0: 10 frames, 64x48 Yuv420P, 1 mid-stream shape change",
            &["from frame 5 (pts 500, 0.500s): 96x64 Yuv420P"][..],
        ),
        (
            "vp9_resize_64x48_96x64.webm",
            "Stream #0: 10 frames, 64x48 Yuv420P, 1 mid-stream shape change",
            &["from frame 5 (pts 500, 0.500s): 96x64 Yuv420P"][..],
        ),
        (
            "mjpeg_mixed_64x48_48x32_64x48.avi",
            "Stream #0: 6 frames, 64x48 YuvJ420P, 2 mid-stream shape changes",
            &[
                "from frame 2 (pts 2, 0.200s): 48x32 YuvJ420P",
                "from frame 4 (pts 4, 0.400s): 64x48 YuvJ420P",
            ][..],
        ),
    ] {
        let out = probe_decode(&spliced(name));
        let decoded = out
            .split_once("Decoded:\n")
            .unwrap_or_else(|| panic!("{name}: no Decoded block:\n{out}"))
            .1;
        let lines: Vec<&str> = decoded.lines().map(str::trim).collect();
        assert_eq!(lines[0], summary, "{name}:\n{out}");
        assert_eq!(&lines[1..], changes, "{name}:\n{out}");
    }
}

#[test]
fn probe_without_decode_does_not_decode() {
    let out = oxideav(&["probe", &spliced("h264_resize_64x48_96x64.h264")]);
    assert!(out.ok, "{}", out.stderr);
    assert!(!out.stdout.contains("Decoded:"), "{}", out.stdout);
}

/// With and without `--codec-option`, the pipeline hands the H.264
/// change to the H.264 encoder,
/// which re-configures: 12 frames decoded (the event is not one), and
/// the output decodes back with the same switch at frame 6.
#[test]
fn h264_switch_is_followed_by_a_reconfiguring_encoder() {
    let input = spliced("h264_resize_64x48_96x64.h264");
    for (tag, extra) in [("options", &["-o", "qp=30"][..]), ("pipeline", &[][..])] {
        let out = scratch_file("stream_params", &format!("h264_{tag}.mkv"));
        let out_s = out.to_str().unwrap();
        let mut args = vec![
            "--no-hwaccel",
            "transcode",
            &input,
            out_s,
            "--codec-video",
            "h264",
        ];
        args.extend_from_slice(extra);
        let r = oxideav(&args);
        assert!(r.ok, "{tag}: {}", r.stderr);
        assert!(
            r.stdout
                .contains("12 pkts in, 12 frames decoded, 12 pkts out"),
            "{tag}: {}",
            r.stdout
        );
        assert!(
            r.stdout.contains("1 mid-stream shape change followed"),
            "{tag}: {}",
            r.stdout
        );
        let back = probe_decode(out_s);
        assert!(
            back.contains("Stream #0: 12 frames, 64x48 Yuv420P, 1 mid-stream shape change")
                && back.contains("from frame 6 (pts 600, 0.600s): 96x64 Yuv420P"),
            "{tag}: output decode:\n{back}"
        );
    }
}

#[test]
fn mjpeg_size_changes_are_followed_with_options() {
    let input = spliced("mjpeg_mixed_64x48_48x32_64x48.avi");
    let out = scratch_file("stream_params", "mjpeg_options.mkv");
    let r = oxideav(&[
        "--no-hwaccel",
        "transcode",
        &input,
        out.to_str().unwrap(),
        "--codec-video",
        "mjpeg",
        "-o",
        "quality=80",
    ]);
    assert!(r.ok, "{}", r.stderr);
    assert!(
        r.stdout
            .contains("6 frames decoded, 6 pkts out, 2 mid-stream shape changes followed"),
        "{}",
        r.stdout
    );
}

/// An encoder that cannot re-configure fails the run with
/// `Error::Unsupported` (exit code 4) naming both shapes, on either
/// route.
#[test]
fn an_encoder_that_cannot_follow_fails_with_both_shapes() {
    for (name, codec_flag, codec, opts, out_name, old, new) in [
        (
            "vp9_resize_64x48_96x64.webm",
            "--codec-video",
            "ffv1",
            &["-o", "version=3"][..],
            "vp9_ffv1_options.mkv",
            "64x48 Yuv420P",
            "96x64 Yuv420P",
        ),
        (
            "vp9_resize_64x48_96x64.webm",
            "--codec-video",
            "ffv1",
            &[][..],
            "vp9_ffv1_pipeline.mkv",
            "64x48 Yuv420P",
            "96x64 Yuv420P",
        ),
        (
            "mp3_rate_44100_32000.mka",
            "--codec-audio",
            "flac",
            &["-o", "compression_level=5"][..],
            "mp3_flac_options.flac",
            "44100 Hz",
            "32000 Hz",
        ),
        (
            "mp3_rate_44100_32000.mka",
            "--codec-audio",
            "pcm_s16le",
            &[][..],
            "mp3_pcm_pipeline.wav",
            "44100 Hz",
            "32000 Hz",
        ),
    ] {
        let input = spliced(name);
        let out = scratch_file("stream_params", out_name);
        let _ = std::fs::remove_file(&out);
        let mut args = vec![
            "--no-hwaccel",
            "transcode",
            &input,
            out.to_str().unwrap(),
            codec_flag,
            codec,
        ];
        args.extend_from_slice(opts);
        let r = oxideav(&args);
        assert!(!r.ok, "{name} → {codec} {opts:?} succeeded: {}", r.stdout);
        assert_eq!(r.code, Some(4), "{name} → {codec}: exit code: {}", r.stderr);
        assert!(
            r.stderr.contains("unsupported")
                && r.stderr.contains("mid-stream")
                && r.stderr.contains(old)
                && r.stderr.contains(new),
            "{name} → {codec} {opts:?}: {}",
            r.stderr
        );
        assert!(
            !out.exists(),
            "{name} → {codec}: a failed run leaves no output"
        );
    }
}

fn json_probe(args: &[&str]) -> serde_json::Value {
    let result = oxideav(args);
    assert!(result.ok, "{}", result.stderr);
    serde_json::from_str(&result.stdout).unwrap_or_else(|e| panic!("{e}\n{}", result.stdout))
}

#[test]
fn probe_json_header_and_packet_scan_are_independent_of_decode() {
    let path = spliced("h264_resize_64x48_96x64.h264");
    let doc = json_probe(&["probe", "--json", &path]);
    assert_eq!(doc["input"], path);
    assert_eq!(doc["format"], "h264");
    assert_eq!(doc["duration_us"], 1_200_000);
    assert_eq!(doc["size_bytes"], std::fs::metadata(&path).unwrap().len());
    let stream = &doc["streams"][0];
    assert_eq!(stream["media_type"], "video");
    assert_eq!(stream["width"], 64);
    assert_eq!(stream["height"], 48);
    assert_eq!(stream["time_base"], serde_json::json!({"num":1,"den":10}));
    for key in ["packets", "decoded"] {
        assert!(stream.get(key).is_none());
    }
    assert!(doc.get("demux_error").is_none());

    let scan = json_probe(&["probe", "--json", "--count-packets", &path]);
    let stream = &scan["streams"][0];
    assert!(stream.get("decoded").is_none());
    assert_eq!(stream["packets"]["count"], 12);
    assert_eq!(stream["packets"]["keyframes"], 2);
    assert!(stream["packets"]["size_bytes"].as_u64().unwrap() > 0);
    assert_eq!(scan.get("demux_error"), Some(&serde_json::Value::Null));

    let text = oxideav(&["probe", "--count-packets", &path]);
    assert!(
        text.ok
            && text
                .stdout
                .contains("Stream #0: 12 packets, 2 flagged keyframes")
    );
    assert!(!text.stdout.contains("Decoded:"));
}

#[test]
fn probe_json_combined_scan_preserves_time_units_and_frame_indices() {
    let path = spliced("mp3_rate_44100_32000.mka");
    let doc = json_probe(&[
        "--no-hwaccel",
        "--threads",
        "1",
        "probe",
        &path,
        "--decode",
        "--count-packets",
        "--json",
    ]);
    let audio = &doc["streams"][0];
    assert_eq!(audio["codec"], "mp3");
    assert_eq!(audio["packets"]["count"], 19);
    assert_eq!(audio["decoded"]["frames"], 19);
    assert_eq!(audio["decoded"]["first"]["sample_rate"], 44100);
    let changes = audio["decoded"]["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["frame"], 11);
    assert_eq!(changes[0]["pts"], 287);
    assert_eq!(changes[0]["shape"]["sample_rate"], 32000);
    assert_eq!(
        audio["decoded"].get("error"),
        Some(&serde_json::Value::Null)
    );
    let video = json_probe(&[
        "--no-hwaccel",
        "probe",
        "--decode",
        "--json",
        &spliced("h264_resize_64x48_96x64.h264"),
    ]);
    let change = &video["streams"][0]["decoded"]["changes"][0];
    assert_eq!(change["frame"], 6);
    assert_eq!(change.get("pts"), Some(&serde_json::Value::Null));
    assert_eq!(change["shape"]["width"], 96);
}

#[test]
fn packet_budget_stops_at_limit_without_looking_ahead() {
    let path = spliced("h264_resize_64x48_96x64.h264");
    for (budget, count, reason) in [("1", 1, "limit"), ("12", 12, "limit"), ("13", 12, "eof")] {
        let doc = json_probe(&["probe", "--json", "--max-packets", budget, &path]);
        assert_eq!(doc["scan"]["packets_read"], count);
        assert_eq!(doc["scan"]["max_packets"], budget.parse::<u64>().unwrap());
        assert_eq!(doc["scan"]["stop_reason"], reason);
        assert_eq!(doc["streams"][0]["packets"]["count"], count);
        assert!(doc["demux_error"].is_null());
    }
    let text = oxideav(&["probe", "--max-packets", "1", &path]);
    assert!(text.ok && text.stdout.contains("Packet limit reached (1)"));
    let text = oxideav(&["probe", "--max-packets", "13", &path]);
    assert!(text.ok && text.stdout.contains("End of input after 12 packets"));
    assert!(!oxideav(&["probe", "--max-packets", "0", &path]).ok);
}

#[test]
fn capped_decode_drains_only_the_selected_packets() {
    let path = spliced("mp3_rate_44100_32000.mka");
    let doc = json_probe(&[
        "--no-hwaccel",
        "probe",
        "--json",
        "--max-packets",
        "4",
        "--decode",
        &path,
    ]);
    assert_eq!(doc["scan"]["stop_reason"], "limit");
    assert_eq!(doc["streams"][0]["packets"]["count"], 4);
    assert_eq!(doc["streams"][0]["decoded"]["frames"], 4);
    assert_eq!(
        doc["streams"][0]["decoded"]["changes"],
        serde_json::json!([])
    );
}

#[test]
fn show_packets_streams_one_json_document_with_matching_totals() {
    let path = spliced("mp3_rate_44100_32000.mka");
    let doc = json_probe(&[
        "--no-hwaccel",
        "probe",
        &path,
        "--json",
        "--decode",
        "--show-packets",
        "--max-packets",
        "6",
    ]);
    let packets = doc["packets"].as_array().unwrap();
    assert_eq!(packets.len(), 6);
    let stream = &doc["streams"][0];
    for (i, pkt) in packets.iter().enumerate() {
        assert_eq!(pkt["stream_index"], stream["index"]);
        assert_eq!(pkt["index"], i);
        assert_eq!(pkt["time_base"], stream["time_base"]);
    }
    let size: u64 = packets
        .iter()
        .map(|p| p["size_bytes"].as_u64().unwrap())
        .sum();
    assert_eq!(stream["packets"]["size_bytes"], size);
    assert_eq!(stream["decoded"]["frames"], 6);
    let text = oxideav(&["probe", &path, "--show-packets", "--max-packets", "2"]);
    assert!(text.ok, "{}", text.stderr);
    assert_eq!(text.stdout.matches("Packet #").count(), 2);
    assert!(text.stdout.contains("Packet #0 stream #0 time_base="));
}

#[test]
fn probe_preserves_demux_indices_and_global_budget_across_stream_filters() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/h264_64x48_two_flac.mkv"
    );
    let full = json_probe(&[
        "probe",
        path,
        "--json",
        "--show-packets",
        "--max-packets",
        "15",
    ]);
    let all = full["packets"].as_array().unwrap();
    let skipped = all[0]["stream_index"].as_u64().unwrap();
    let selected = (0..3).filter(|i| *i != skipped).collect::<Vec<_>>();
    let nums = format!("{},{}", selected[1], selected[0]);
    let probe = json_probe(&[
        "--no-hwaccel",
        "probe",
        path,
        "--json",
        "--decode",
        "--show-packets",
        "--select-stream",
        &nums,
        "--select-stream",
        &selected[0].to_string(),
        "--max-packets",
        "15",
    ]);
    let expected: Vec<_> = all
        .iter()
        .filter(|p| p["stream_index"] != skipped)
        .cloned()
        .collect();
    assert!(!expected.is_empty());
    assert_eq!(probe["packets"].as_array().unwrap(), &expected);
    assert_eq!(probe["scan"], full["scan"]);
    assert_eq!(probe["duration_us"], full["duration_us"]);
    let streams = probe["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    for (stream, index) in streams.iter().zip(selected) {
        assert_eq!(stream["index"], index);
        assert!(stream["decoded"].is_object());
        assert_eq!(
            stream["packets"],
            full["streams"][index as usize]["packets"]
        );
    }
    let none = json_probe(&[
        "probe",
        path,
        "--json",
        "--select-stream",
        &nums,
        "--show-packets",
        "--max-packets",
        "1",
    ]);
    assert_eq!(none["packets"], serde_json::json!([]));
    let failed = oxideav(&["probe", path, "--json", "--select-stream", "8"]);
    assert!(!failed.ok && failed.stdout.is_empty() && failed.stderr.contains("no stream #8"));
    let bad = oxideav(&[
        "probe",
        path,
        "--decode",
        "--select-stream",
        "1",
        "--decoder-option",
        "0:unknown=1",
    ]);
    assert!(!bad.ok && bad.stderr.contains("outside --select-stream"));
    let text = oxideav(&["probe", path, "--select-stream", "1", "--show-packets"]);
    assert!(
        text.ok
            && text.stdout.contains("Stream #1")
            && !text.stdout.contains("Stream #0")
            && !text.stdout.contains("stream #2")
    );
}

#[test]
fn keyframe_listing_keeps_interframes_in_summary() {
    let path = spliced("h264_resize_64x48_96x64.h264");
    let doc = json_probe(&[
        "probe",
        &path,
        "--json",
        "--show-packets",
        "--keyframes-only",
    ]);
    let listed = doc["packets"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|p| p["keyframe"] == true));
    assert_eq!(doc["streams"][0]["packets"]["count"], 12);
    assert!(!oxideav(&["probe", &path, "--keyframes-only"]).ok);
}

#[test]
fn probe_lists_matching_nal_and_sei_headers_in_mp4_and_matroska() {
    let mut expected = None;
    for ext in ["mp4", "mkv"] {
        let path = format!(
            "{}/tests/fixtures/h264_testsrc_128x96_25f.{ext}",
            env!("CARGO_MANIFEST_DIR")
        );
        let doc = json_probe(&[
            "--no-hwaccel",
            "probe",
            &path,
            "--json",
            "--show-packets",
            "--show-nals",
            "--max-packets",
            "3",
        ]);
        let packets = doc["packets"].as_array().unwrap();
        assert_eq!(packets.len(), 3);
        let units = &packets[0]["nal_units"];
        assert_eq!(units[0]["offset"], 4);
        assert_eq!(units[0]["nal_unit_type"], 6);
        assert_eq!(
            units[0]["sei"][0],
            serde_json::json!({"payload_type":5,"rbsp_offset":0,"size_bytes":666})
        );
        assert_eq!(units[1]["nal_unit_type"], 5);
        assert_eq!(units[1]["vcl"], true);
        for packet in packets {
            let mut offset = 0u64;
            for unit in packet["nal_units"].as_array().unwrap() {
                assert_eq!(unit["offset"], offset + 4);
                offset += 4 + unit["size_bytes"].as_u64().unwrap();
            }
            assert_eq!(packet["size_bytes"], offset);
        }
        if let Some(other) = expected.replace(units.clone()) {
            assert_eq!(other, *units);
        }
    }
}

#[test]
fn nal_inspection_is_opt_in_and_skips_audio_packets() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/h264_64x48_two_flac.mkv"
    );
    let mut args = vec![
        "probe",
        path,
        "--show-packets",
        "--max-packets",
        "15",
        "--json",
    ];
    let before = json_probe(&args);
    args.push("--show-nals");
    let mut after = json_probe(&args);
    let mut video = 0;
    for packet in after["packets"].as_array_mut().unwrap() {
        let has_units = packet
            .as_object_mut()
            .unwrap()
            .remove("nal_units")
            .is_some();
        assert_eq!(has_units, packet["stream_index"] == 0);
        video += usize::from(has_units);
    }
    assert!((1..15).contains(&video));
    assert_eq!(after, before);
    let text = oxideav(&[
        "probe",
        path,
        "--show-packets",
        "--keyframes-only",
        "--show-nals",
        "--max-packets",
        "15",
    ]);
    assert!(text.ok, "{}", text.stderr);
    assert!(text.stdout.contains("NAL offset=4"));
    assert!(text.stdout.contains("SEI payload_type=5"));
    assert!(!oxideav(&["probe", path, "--show-nals"]).ok);
}
