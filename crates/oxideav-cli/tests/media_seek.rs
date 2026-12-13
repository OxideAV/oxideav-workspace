//! Seek back through CLI-produced files after reaching EOF. Compare
//! random-access packets against the sequential read, including payload,
//! presentation and decode timestamps. No external programs are needed.

mod common;

use common::{ctx, oxideav, scratch_file};
use oxideav::pipeline::{CodecPreferences, make_decoder_with};
use oxideav_core::{Demuxer, Error, Frame, MediaType, Packet, RuntimeContext, TimeBase};
use std::fs::File;
use std::path::{Path, PathBuf};

fn transcode(src: &Path, name: &str, options: &[&str]) -> PathBuf {
    let dest = scratch_file(&format!("seeking-{}", std::process::id()), name);
    let mut args = vec![
        "--threads",
        "1",
        "--no-hwaccel",
        "transcode",
        src.to_str().unwrap(),
        dest.to_str().unwrap(),
    ];
    args.extend_from_slice(options);
    let run = oxideav(&args);
    assert!(run.ok, "{args:?} {}", run.stderr);
    dest
}

fn open(ctx: &RuntimeContext, format: &str, path: &Path) -> Box<dyn Demuxer> {
    ctx.containers
        .open_demuxer(format, Box::new(File::open(path).unwrap()), &ctx.codecs)
        .unwrap()
}

fn packet(demux: &mut dyn Demuxer, index: u32) -> Option<Packet> {
    loop {
        match demux.next_packet() {
            Ok(p) if p.stream_index == index && !p.flags.header => return Some(p),
            Ok(_) => continue,
            Err(Error::Eof) => return None,
            Err(e) => panic!("{} read error: {e}", demux.format_name()),
        }
    }
}

#[test]
fn video_seeks_to_preceding_keyframe_and_resumes() {
    let ctx = ctx();
    let input = scratch_file(&format!("seeking-{}", std::process::id()), "moving.y4m");
    let mut y4m = b"YUV4MPEG2 W32 H32 F25:1 Ip A1:1 C420jpeg\n".to_vec();
    for frame in 0..25 {
        y4m.extend(b"FRAME\n");
        y4m.extend((0..1024).map(|i| 16 + ((i + frame * 4) % 220) as u8));
        y4m.extend([128; 512]);
    }
    std::fs::write(&input, y4m).unwrap();
    for (name, format, codec, group) in [
        ("reordered.mp4", "mp4", "h264", 5),
        ("reordered.mov", "mov", "h264", 5),
        ("reordered.mkv", "matroska", "h264", 5),
        ("intra.avi", "avi", "mjpeg", 1),
        ("sequence.avifs", "heif", "av1", 1),
    ] {
        let mut args = vec!["--codec-video", codec];
        if group > 1 {
            args.extend(["-o", "gop=5", "-o", "bframes=2"]);
        }
        let file = transcode(&input, name, &args);
        let mut d = open(&ctx, format, &file);
        let s = d
            .streams()
            .iter()
            .find(|s| s.params.codec_id.as_str() == codec)
            .unwrap_or_else(|| panic!("{name} lacks a {codec} track"))
            .clone();
        assert_eq!(s.params.media_type, MediaType::Video);
        let reference: Vec<_> = std::iter::from_fn(|| packet(&mut *d, s.index)).collect();
        assert_eq!(reference.len(), 25, "{name}");
        assert_eq!(
            reference.windows(2).any(|p| p[0].pts > p[1].pts),
            group > 1,
            "{name} picture order"
        );
        let keys: Vec<_> = reference
            .iter()
            .enumerate()
            .filter(|(_, p)| p.flags.keyframe)
            .collect();
        assert_eq!(keys.len(), (25 / group) as usize, "{name}");
        let tick = TimeBase::new(1, 25).rescale(1, s.time_base);
        let first = reference[0].pts.unwrap();
        // End, rewind, exact keyframe, inter picture, just before a keyframe,
        // then the same keyframe again. Seek targets are presentation times.
        for frame in [24, 0, 10, 17, 4, 10, 2, 20] {
            let target = first + frame * tick;
            let (index, expected) = keys[(frame / group) as usize];
            assert_eq!(expected.pts, Some(first + (frame / group) * group * tick));
            let landed = d.seek_to(s.index, target).unwrap();
            // MOV reports the landed decode timestamp. The picture must
            // still be the last keyframe at or before the requested PTS.
            let reported = if format == "mov" {
                expected.dts
            } else {
                expected.pts
            };
            assert_eq!(Some(landed), reported, "{name} -> frame {frame}");
            for wanted in reference[index..].iter().take(4) {
                let got = packet(&mut *d, s.index).unwrap();
                assert_eq!(
                    (got.pts, got.dts, got.duration),
                    (wanted.pts, wanted.dts, wanted.duration),
                    "{name} -> frame {frame}"
                );
                assert_eq!(got.flags.keyframe, wanted.flags.keyframe, "{name}");
                assert!(
                    got.data == wanted.data,
                    "{name} -> frame {frame}: payload differs at {:?}",
                    got.pts
                );
            }
        }
        assert!(
            d.seek_to(999, 0).is_err(),
            "{name} should reject an invalid index"
        );
    }
}

/// Interleaved 5.1 PCM with distinct samples on every channel, crossing
/// several 4096-sample boundaries and ending in a partial block.
fn make_wav() -> (PathBuf, Vec<u8>) {
    let path = scratch_file(&format!("seeking-{}", std::process::id()), "surround.wav");
    let samples: Vec<_> = (0..12_345_i32)
        .flat_map(|i| {
            (0..6).flat_map(move |ch| ((i * (1 + ch * 13) + ch * 127) as i16).to_le_bytes())
        })
        .collect();
    let mut wav = Vec::from(*b"RIFF");
    wav.extend((60 + samples.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(40_u32.to_le_bytes());
    wav.extend(0xfffe_u16.to_le_bytes());
    wav.extend(6_u16.to_le_bytes());
    wav.extend(48_000_u32.to_le_bytes());
    wav.extend((48_000_u32 * 12).to_le_bytes());
    wav.extend(12_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(22_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(0x60f_u32.to_le_bytes());
    wav.extend([1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
    wav.extend(b"data");
    wav.extend((samples.len() as u32).to_le_bytes());
    wav.extend(&samples);
    std::fs::write(&path, wav).unwrap();
    (path, samples)
}

#[test]
fn multichannel_seek_restores_the_correct_sample_in_all_six_channels() {
    let ctx = ctx();
    // Match the --no-hwaccel policy used to create the fixtures.
    let prefs = CodecPreferences::default().with_no_hardware(true);
    let (wav, samples) = make_wav();
    for (fmt, path) in [
        ("wav", wav.clone()),
        (
            "mov",
            transcode(&wav, "pcm.mov", &["--codec-audio", "pcm_s16le"]),
        ),
        (
            "flac",
            transcode(&wav, "lossless.flac", &["--codec-audio", "flac"]),
        ),
    ] {
        let mut d = open(&ctx, fmt, &path);
        let stream = d.streams()[0].clone();
        assert_eq!(stream.params.channels, Some(6), "{fmt}");
        assert_eq!(stream.params.sample_rate, Some(48_000), "{fmt}");
        assert_eq!(stream.time_base, TimeBase::new(1, 48_000), "{fmt}");
        while packet(&mut *d, 0).is_some() {}
        for target in [12_344, 0, 4095, 4096, 4097, 8192, 11, 12_344] {
            let start = d.seek_to(0, target).unwrap();
            assert!(
                (0..=target).contains(&start),
                "{fmt} -> {target} landed at {start}"
            );
            if fmt != "flac" {
                assert_eq!(start, target, "{fmt} PCM should be sample-accurate");
            }
            let p = packet(&mut *d, 0).unwrap();
            assert_eq!(p.pts, Some(start), "{fmt} -> {target}");
            let mut decoder = make_decoder_with(&ctx.codecs, &stream.params, &prefs).unwrap();
            decoder.send_packet(&p).unwrap();
            // Each seek is a fresh, one-packet decode. Release any
            // buffered samples without reading past the target packet.
            decoder.flush().unwrap();
            let frame = loop {
                match decoder.receive_frame().unwrap_or_else(|e| {
                    panic!("{fmt} failed to decode packet at {start} after seek to {target}: {e}")
                }) {
                    Frame::Audio(a) => break a,
                    Frame::StreamParams(_) => continue,
                    f => panic!("{fmt} unexpected frame {f:?}"),
                }
            };
            assert!(
                target < start + i64::from(frame.samples),
                "{fmt} did not cover {target}"
            );
            let offset = start as usize * 12;
            let end = offset + frame.samples as usize * 12;
            assert!(
                frame.data[0] == samples[offset..end],
                "{fmt} samples differ at {start}"
            );
        }
    }
}
