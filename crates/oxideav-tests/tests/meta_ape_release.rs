//! APE through `oxideav_meta::register_all`. Check both native container
//! demuxing and whole-file codec dispatch by payload magic, including
//! byte-exact PCM through the registered encoder and decoder.
//!
//! Fixture legs skip when `docs/audio/ape/fixtures/` is not staged.

use std::path::{Path, PathBuf};

use oxideav_core::{
    AudioFrame, CodecId, CodecParameters, Error, Frame, Packet, RuntimeContext, SampleFormat,
    TimeBase,
};

fn fixtures_root() -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/audio/ape/fixtures");
    p.join("noise_stereo/input.ape").exists().then_some(p)
}

/// (name, channels, sample rate, expected total samples per channel).
const CORPUS: &[(&str, u16, u32, usize)] = &[
    ("left_silent_stereo", 2, 44_100, 3_000),
    ("noise_stereo", 2, 44_100, 6_000),
    ("silence_mono8k", 1, 8_000, 1_600),
    ("silence_stereo", 2, 44_100, 22_050),
    ("tone_lr_equal", 2, 44_100, 13_230),
    ("two_frame_mono8k", 1, 8_000, 78_728),
    ("zeros_then_noise_mono", 1, 0, 0),
];

fn meta_ctx() -> RuntimeContext {
    let mut ctx = RuntimeContext::new();
    oxideav_meta::register_all(&mut ctx);
    ctx
}

fn decode_all(ctx: &RuntimeContext, file: &[u8], rate: u32) -> (Vec<u8>, Vec<u32>) {
    let id = ctx
        .codecs
        .resolve_payload_magic_ref(file)
        .expect("'MAC ' resolves through register_all")
        .clone();
    assert_eq!(id.as_str(), "ape");
    let mut dec = ctx
        .codecs
        .first_decoder(&CodecParameters::audio(id))
        .expect("meta-registered ape decoder");
    let tb = TimeBase::new(1, rate.max(1) as i64);
    // Split into ~1 KiB packets to exercise the accumulator.
    for chunk in file.chunks(1024) {
        dec.send_packet(&Packet::new(0, tb, chunk.to_vec()))
            .expect("send");
    }
    dec.flush().expect("flush");
    let mut pcm = Vec::new();
    let mut counts = Vec::new();
    loop {
        match dec.receive_frame() {
            Ok(Frame::Audio(a)) => {
                assert_eq!(a.data.len(), 1, "interleaved: one plane");
                counts.push(a.samples);
                pcm.extend_from_slice(&a.data[0]);
            }
            Ok(f) if f.is_stream_params() => {}
            Ok(other) => panic!("expected audio, got {other:?}"),
            Err(Error::Eof) => break,
            Err(e) => panic!("decode error: {e:?}"),
        }
    }
    (pcm, counts)
}

/// `register_all` (with the default `all` bundle) installs the `ape`
/// codec id with decoder + encoder factories and the payload-magic
/// claim.
#[test]
fn register_all_wires_ape_decoder_encoder_and_magic() {
    let ctx = meta_ctx();
    let id = ctx
        .codecs
        .resolve_payload_magic_ref(b"MAC \x96\x0f\x00\x00")
        .expect("magic claim installed");
    assert_eq!(id.as_str(), "ape");
    let params = CodecParameters::audio(id.clone());
    assert!(ctx.codecs.first_decoder(&params).is_ok());
    assert!(
        ctx.codecs.has_encoder(id),
        "ape 0.0.4 registers its encoder factory"
    );
    // The factory needs the stream shape: bare audio params (no
    // sample rate / channels) are declined with a typed error rather
    // than deferred to encode time.
    assert!(ctx.codecs.first_encoder(&params).is_err());
    assert!(ctx.codecs.first_encoder(&encode_params(8_000, 1)).is_ok());
}

/// Encoder-side stream parameters: S16 interleaved at `rate` Hz,
/// `channels` wide, with a small frame so a short input spans several
/// APE frames.
fn encode_params(rate: u32, channels: u16) -> CodecParameters {
    let mut p = CodecParameters::audio(CodecId::new("ape"));
    p.sample_rate = Some(rate);
    p.channels = Some(channels);
    p.sample_format = Some(SampleFormat::S16);
    p.options = p.options.set("blocks_per_frame", "256");
    p
}

/// Hand-assembled interleaved S16 LE input: a deterministic ramp on
/// the left, a slowly varying square on the right — not a fixture.
fn synthetic_s16(samples: usize, channels: u16) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples * usize::from(channels) * 2);
    for i in 0..samples {
        for ch in 0..channels {
            let v: i16 = if ch == 0 {
                ((i as i32 * 37) % 20_000 - 10_000) as i16
            } else if (i / 64) % 2 == 0 {
                7_000
            } else {
                -7_000
            };
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    bytes
}

/// Registry encode → registry decode, both factories resolved through
/// `register_all`: the encoder emits one complete `.ape` file at
/// flush, the file self-identifies through the payload-magic index,
/// and the decoded PCM is byte-exact against the input.
#[test]
fn register_all_encode_decode_round_trip_is_byte_exact() {
    let ctx = meta_ctx();
    for (rate, channels, samples) in [(8_000u32, 1u16, 1_000usize), (44_100, 2, 700)] {
        let params = encode_params(rate, channels);
        let input = synthetic_s16(samples, channels);
        let mut enc = ctx
            .codecs
            .first_encoder(&params)
            .expect("meta-registered ape encoder");
        // Ragged chunking across frame boundaries (whole-file contract:
        // any chunking is fine, the file finalises at flush).
        let frame_bytes = usize::from(channels) * 2;
        for chunk in input.chunks(154 * frame_bytes) {
            enc.send_frame(&Frame::Audio(AudioFrame {
                samples: (chunk.len() / frame_bytes) as u32,
                pts: None,
                data: vec![chunk.to_vec()],
            }))
            .expect("send frame");
        }
        assert!(matches!(enc.receive_packet(), Err(Error::NeedMore)));
        enc.flush().expect("flush");
        let file = enc.receive_packet().expect("the complete .ape file");
        assert_eq!(file.duration, Some(samples as i64), "{rate}/{channels}");
        assert!(matches!(enc.receive_packet(), Err(Error::Eof)));

        // The emitted file resolves through the aggregator's magic
        // index and decodes through the registry decoder.
        let (pcm, counts) = decode_all(&ctx, &file.data, rate);
        assert_eq!(
            counts.iter().sum::<u32>() as usize,
            samples,
            "{rate}/{channels}: samples per channel"
        );
        assert!(counts.len() >= 2, "{rate}/{channels}: multi-frame file");
        assert_eq!(pcm, input, "{rate}/{channels}: PCM must be byte-exact");
    }
}

/// Every staged docs fixture decodes byte-exact against its
/// `expected.pcm` through the aggregator-registered decoder.
#[test]
fn docs_fixtures_decode_byte_exact_via_register_all() {
    let Some(root) = fixtures_root() else {
        eprintln!("skipping: docs/audio/ape/fixtures not staged");
        return;
    };
    let ctx = meta_ctx();
    let mut checked = 0;
    for &(name, ch, rate, total) in CORPUS {
        let dir = root.join(name);
        let (Ok(file), Ok(expected)) = (
            std::fs::read(dir.join("input.ape")),
            std::fs::read(dir.join("expected.pcm")),
        ) else {
            eprintln!("skipping {name}: fixture pair missing");
            continue;
        };
        let (pcm, counts) = decode_all(&ctx, &file, rate);
        assert_eq!(pcm.len(), expected.len(), "{name}: PCM byte length");
        assert_eq!(pcm, expected, "{name}: PCM must be byte-exact");
        let samples: u32 = counts.iter().sum();
        if total != 0 {
            assert_eq!(samples as usize, total, "{name}: samples per channel");
            assert_eq!(pcm.len(), total * ch as usize * 2, "{name}: s16le layout");
        } else {
            assert_eq!(pcm.len() % 2, 0, "{name}: s16le layout");
        }
        checked += 1;
    }
    assert!(
        checked >= 6,
        "expected the staged corpus, checked {checked}"
    );
}

/// APE supports both whole-file codec packets and a native demuxer that
/// emits individual APE frames. Verify both routes on the same input.
#[test]
fn register_all_wires_ape_container_and_payload_magic() {
    use oxideav_ape::{CompressionLevel, EncoderConfig, encode_pcm};

    let samples: Vec<i32> = (0..700).map(|n| n * 32 - 4096).collect();
    let cfg = EncoderConfig::new(CompressionLevel::Fast, 1, 8000, 16).with_blocks_per_frame(256);
    let file = encode_pcm(cfg, &[samples]).unwrap();
    let ctx = meta_ctx();
    let (whole_file_pcm, counts) = decode_all(&ctx, &file, 8000);
    assert_eq!(counts, [256, 256, 188]);

    let mut input = std::io::Cursor::new(file);
    assert_eq!(ctx.containers.container_for_extension("ape"), Some("ape"));
    let name = ctx.containers.probe_input(&mut input, None).unwrap();
    assert_eq!(name, "ape");
    let mut demux = ctx
        .containers
        .open_demuxer(&name, Box::new(input), &ctx.codecs)
        .unwrap();
    let stream = &demux.streams()[0];
    assert_eq!(stream.params.codec_id.as_str(), "ape");
    assert_eq!(stream.duration, Some(700));
    let mut dec = ctx.codecs.first_decoder(&stream.params).unwrap();
    let mut pcm = Vec::new();
    for (pts, samples) in [(0, 256), (256, 256), (512, 188)] {
        let packet = demux.next_packet().unwrap();
        assert_eq!(packet.pts, Some(pts));
        assert_eq!(packet.duration, Some(samples));
        dec.send_packet(&packet).unwrap();
        let Frame::Audio(frame) = dec.receive_frame().unwrap() else {
            panic!("expected APE audio");
        };
        assert_eq!(frame.pts, packet.pts);
        assert_eq!(i64::from(frame.samples), samples);
        pcm.extend_from_slice(&frame.data[0]);
    }
    assert!(matches!(demux.next_packet(), Err(Error::Eof)));
    assert_eq!(pcm, whole_file_pcm);
}
