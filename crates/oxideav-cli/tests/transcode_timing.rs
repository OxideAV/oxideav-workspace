//! Encoder options, deferred frames and video time bases at the CLI boundary.
//! The input has 25 H.264 pictures in one second at 512 ticks per picture.

mod common;

use common::{ctx, fixtures, oxideav, scratch_file};
use oxideav_core::{Error, Frame, RuntimeContext, TimeBase};
use std::path::Path;
use std::{fs, fs::File};

const INPUT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/h264_testsrc_128x96_25f.mp4"
);

/// Re-open and decode the actual timed track, ignoring a HEIF cover still.
fn check_video(ctx: &RuntimeContext, path: &Path, container: &str, codec: &str, count: usize) {
    let mut demux = ctx
        .containers
        .open_demuxer(container, Box::new(File::open(path).unwrap()), &ctx.codecs)
        .unwrap();
    let stream = demux
        .streams()
        .iter()
        .find(|s| s.params.codec_id.as_str() == codec)
        .unwrap()
        .clone();
    let mut decoder = ctx.codecs.first_decoder(&stream.params).unwrap();
    let mut decoded = 0;
    let mut next_pts = 0;
    loop {
        let eof = match demux.next_packet() {
            Ok(p) if p.stream_index == stream.index => {
                assert_eq!(
                    p.time_base.rescale(p.pts.unwrap(), TimeBase::MILLIS),
                    next_pts
                );
                next_pts += 40;
                decoder.send_packet(&p).unwrap();
                false
            }
            Ok(_) => continue,
            Err(Error::Eof) => {
                decoder.flush().unwrap();
                true
            }
            Err(e) => panic!("{e}"),
        };
        loop {
            match decoder.receive_frame() {
                Ok(Frame::Video(_)) => decoded += 1,
                Ok(Frame::StreamParams(_)) => {}
                Err(Error::NeedMore | Error::Eof) => break,
                other => panic!("unexpected decoder result {other:?}"),
            }
        }
        if eof {
            break;
        }
    }
    assert_eq!(decoded, count);
    assert_eq!(
        stream
            .time_base
            .rescale(stream.duration.unwrap(), TimeBase::MILLIS),
        40 * count as i64,
        "{}",
        path.display()
    );
}

#[test]
fn options_keep_all_pictures_and_mp4_selects_avcc() {
    let ctx = ctx();
    for (name, container, codec, extra) in [
        ("default.avi", "avi", "mjpeg", &[][..]),
        ("quality.avi", "avi", "mjpeg", &["-o", "quality=85"][..]),
        ("default.mp4", "mp4", "h264", &[][..]),
        ("avcc.mp4", "mp4", "h264", &["-o", "format=avcc"][..]),
    ] {
        let out = scratch_file("timing", name);
        let mut args = vec![
            "--no-hwaccel",
            "--threads",
            "2",
            "transcode",
            INPUT,
            out.to_str().unwrap(),
            "--codec-video",
            codec,
        ];
        args.extend_from_slice(extra);
        let r = oxideav(&args);
        assert!(r.ok, "{args:?}: {}", r.stderr);
        check_video(&ctx, &out, container, codec, 25);
    }
}

/// A clip shorter than the decoder's reorder delay. Re-mux the first
/// three packets of the existing fixture, without an external encoder.
#[test]
fn short_clip_drains_at_eof_and_reaches_the_timed_av1_track() {
    let ctx = ctx();
    let short = scratch_file("timing", "short.mp4");
    let mut demux = ctx
        .containers
        .open_demuxer("mp4", Box::new(File::open(INPUT).unwrap()), &ctx.codecs)
        .unwrap();
    let mut stream = demux.streams()[0].clone();
    stream.params.options = Default::default();
    stream.duration = Some(3 * 512);
    stream.start_time = Some(0);
    let mut mux = ctx
        .containers
        .open_muxer("mp4", Box::new(File::create(&short).unwrap()), &[stream])
        .unwrap();
    mux.write_header().unwrap();
    for i in 0..3 {
        let pkt = demux
            .next_packet()
            .unwrap()
            .with_pts(i * 512)
            .with_dts(i * 512);
        mux.write_packet(&pkt).unwrap();
    }
    mux.write_trailer().unwrap();
    drop(mux);
    let input = short.to_str().unwrap();
    let seq = scratch_file("timing", "short.avifs");
    let r = oxideav(&[
        "--no-hwaccel",
        "transcode",
        input,
        seq.to_str().unwrap(),
        "--codec-video",
        "heif",
        "-o",
        "codec=av1",
        "-o",
        "quality=85",
    ]);
    assert!(r.ok, "{}", r.stderr);
    assert_eq!(&fs::read(&seq).unwrap()[8..12], b"avis");
    check_video(&ctx, &seq, "heif", "av1", 3);

    #[cfg(feature = "convert")]
    for threads in ["1", "2"] {
        let seq = scratch_file("timing", &format!("convert-{threads}.avifs"));
        let r = oxideav(&[
            "--no-hwaccel",
            "--threads",
            threads,
            "convert",
            input,
            "--opt",
            "codec=av1",
            seq.to_str().unwrap(),
        ]);
        assert!(
            r.ok && r.stderr.contains("3 packet(s) encoded"),
            "{}",
            r.stderr
        );
        assert_eq!(&fs::read(&seq).unwrap()[8..12], b"avis");
        check_video(&ctx, &seq, "heif", "av1", 3);
    }
}

#[test]
fn job_params_reach_the_encoder_and_reject_unknown_or_invalid_values() {
    let input = fixtures().join("sips_rgb_96x80.expected.png");
    let run = |threads: &str, output: &Path, codec: &str, params: &str| {
        let job = format!(
            r#"{{"{}":{{"video":[{{"from":"{}","codec":"{}","codec_params":{}}}]}}}}"#,
            output.to_str().unwrap().replace('\\', "/"),
            input.to_str().unwrap().replace('\\', "/"),
            codec,
            params
        );
        oxideav(&[
            "--no-hwaccel",
            "--threads",
            threads,
            "run",
            "--inline",
            &job,
        ])
    };
    let mut files = Vec::new();
    for (threads, quality) in [("1", 1), ("2", 100)] {
        let path = scratch_file("timing", &format!("quality-{quality}.jpg"));
        let r = run(
            threads,
            &path,
            "mjpeg",
            &format!(r#"{{"quality":{quality}}}"#),
        );
        assert!(r.ok, "{}", r.stderr);
        files.push(fs::read(path).unwrap());
    }
    assert_ne!(files[0], files[1]);
    let avif = scratch_file("timing", "job.avif");
    let r = run("1", &avif, "heif", r#"{"codec":"av1"}"#);
    assert!(r.ok, "{}", r.stderr);
    assert_eq!(&fs::read(avif).unwrap()[8..12], b"avif");
    for params in [
        r#"{"qualty":85}"#,
        r#"{"quality":101}"#,
        r#"{"width":4294967360}"#,
    ] {
        let path = scratch_file("timing", "refused.jpg");
        let r = run("2", &path, "mjpeg", params);
        assert_eq!(r.code, Some(3), "{params}: {}", r.stderr);
        assert!(!path.exists());
    }
}

#[test]
fn validation_checks_encoder_schemas_without_reading_the_source() {
    let valid = r#"{"out.avif":{"video":[{"from":"missing.png","codec":"heif","codec_params":{"codec":"av1"}}]}}"#;
    let custom = r#"{"out.avifs":{"video":[{"from":"missing.mp4","codec":"av1","codec_params":{"gop":3}}]}}"#;
    for action in ["validate", "dry-run"] {
        for accepted in [valid, custom] {
            let r = oxideav(&[action, "--inline", accepted]);
            assert!(r.ok, "{action}: {}", r.stderr);
        }
        for (job, key) in [
            (valid.replace("av1", "vp9"), "codec"),
            (valid.replace("\"codec\":\"av1\"", "\"bogus\":42"), "bogus"),
            (valid.replace("\"codec\":\"heif\",", ""), "codec_params"),
            (
                valid.replace("\"from\":", "\"convert\":\"rgba\",\"from\":"),
                "convert",
            ),
        ] {
            let r = oxideav(&[action, "--inline", &job]);
            assert_eq!(r.code, Some(3), "{action}: {}", r.stderr);
            assert!(r.stderr.contains(key), "{job}: {}", r.stderr);
        }
    }
}

#[test]
fn option_rejection_does_not_fall_back_to_unconfigured_h264() {
    for option in ["bogus=1", "qp=52", "crf=NaN"] {
        let path = scratch_file("timing", "invalid.mp4");
        let r = oxideav(&[
            "--no-hwaccel",
            "transcode",
            INPUT,
            path.to_str().unwrap(),
            "--codec-video",
            "h264",
            "-o",
            option,
        ]);
        assert_eq!(r.code, Some(3), "{option}: {}", r.stderr);
        assert!(
            r.stderr.contains(option.split_once('=').unwrap().0),
            "{option}: {}",
            r.stderr
        );
        assert!(!path.exists());
    }
}
