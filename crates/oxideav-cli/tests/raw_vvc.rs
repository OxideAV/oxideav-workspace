//! Raw VVC through the installed codec and container registries.

mod common;
use common::{oxideav, scratch_file};
use std::fs;

#[test]
fn transcode_probe_and_remux_raw_vvc() {
    let tag = format!("raw-vvc-{}", std::process::id());
    let source = scratch_file(&tag, "source.y4m");
    let raw = scratch_file(&tag, "stream.vvc");
    let copy = scratch_file(&tag, "copy.266");
    let mut y4m = b"YUV4MPEG2 W64 H48 F25:1 Ip A1:1 C420jpeg\n".to_vec();
    for i in 0..3 {
        y4m.extend_from_slice(b"FRAME\n");
        y4m.extend((0..64 * 48).map(|j| (30 + (j / 64 + j % 64 + i) % 150) as u8));
        y4m.extend_from_slice(&[128; 64 * 48 / 2]);
    }
    fs::write(&source, y4m).unwrap();
    let path = raw.to_str().unwrap();
    let t = oxideav(&[
        "--no-hwaccel",
        "--threads",
        "1",
        "transcode",
        source.to_str().unwrap(),
        path,
        "--codec-video",
        "h266",
    ]);
    assert!(t.ok, "{}", t.stderr);
    let probe = |options: &[&str]| {
        let mut args = vec![
            "--no-hwaccel",
            "probe",
            "--decode",
            "--json",
            "--count-packets",
            path,
        ];
        for option in options {
            args.extend(["--decoder-option", *option]);
        }
        oxideav(&args)
    };
    let p = probe(&["0:verify_picture_hash=1", "0:output_layer_set=-1"]);
    assert!(p.ok, "{}", p.stderr);
    let doc: serde_json::Value = serde_json::from_str(&p.stdout).unwrap();
    assert_eq!(doc["format"], "h266");
    let stream = &doc["streams"][0];
    assert_eq!(stream["packets"]["count"], 3);
    assert_eq!(stream["decoded"]["frames"], 3);
    assert_eq!(stream["decoded"]["first"]["width"], 64);
    assert_eq!(stream["decoded"]["first"]["height"], 48);
    assert!(stream["decoded"]["error"].is_null());
    let r = oxideav(&["remux", path, copy.to_str().unwrap()]);
    assert!(r.ok, "{}", r.stderr);
    assert_eq!(fs::read(&raw).unwrap(), fs::read(&copy).unwrap());

    // A decoder open failure appears in the report. Packet counting
    // still completes independently.
    let p = probe(&["0:output_layer_set=999"]);
    assert!(p.ok, "{}", p.stderr);
    let doc: serde_json::Value = serde_json::from_str(&p.stdout).unwrap();
    let stream = &doc["streams"][0];
    assert_eq!(stream["packets"]["count"], 3);
    assert_eq!(stream["decoded"]["frames"], 0);
    assert!(
        stream["decoded"]["error"]
            .as_str()
            .unwrap()
            .contains("output_layer_set")
    );
    for arg in [
        "missing_index",
        "0:=a",
        "1:verify_picture_hash=1",
        "0:unknown_option=true",
    ] {
        let r = probe(&[arg]);
        assert!(
            !r.ok && r.stdout.is_empty(),
            "{arg}: {} {}",
            r.stdout,
            r.stderr
        );
    }
}
