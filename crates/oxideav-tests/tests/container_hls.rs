//! HTTP Live Streaming through the registries, the way the tools open
//! it: `sources.open(uri)` → probe → `open_demuxer`, with the wiring
//! of `oxideav-cli/src/hls_input.rs` installed.
//!
//! The ladders are the fixtures `oxideav-hls` vendors
//! (`crates/oxideav-hls/tests/fixtures`, made by its `make.sh`): a
//! fragmented-MP4 ladder with a separate audio rendition, a transport
//! stream playlist, the same under AES-128, and the byte-range form.
//! No ffmpeg and no network: the HTTP legs talk to a loopback server
//! started here, through the real `oxideav-http` driver.
//!
//! What is held: every picture and every sound of a presentation is
//! the one its segments give when joined end to end and read as one
//! file by `oxideav-mp4` / `oxideav-mpegts`.

#[path = "../../oxideav-cli/src/hls_input.rs"]
mod hls_input;

use std::io::Cursor;
use std::path::PathBuf;

use oxideav_core::{Demuxer, Error, Frame, ReadSeek, RuntimeContext, SourceOutput};
use oxideav_pipeline::{CodecPreferences, make_decoder_with};
use oxideav_tests::http_fixture::FixtureServer;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../oxideav-hls/tests/fixtures")
}

fn fixture(rel: &str) -> Vec<u8> {
    let path = fixtures().join(rel);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn local(rel: &str) -> String {
    fixtures().join(rel).to_str().unwrap().to_owned()
}

/// Every sibling registered, and HLS wired as in `oxideav` and
/// `oxideplay`.
fn context() -> RuntimeContext {
    let mut ctx = RuntimeContext::new();
    oxideav_meta::register_all(&mut ctx);
    hls_input::install(&mut ctx, Default::default());
    ctx
}

/// A text fixture, with the line ends the repository holds whatever
/// the checkout made of them.
fn fixture_text(rel: &str) -> String {
    String::from_utf8(fixture(rel))
        .unwrap()
        .replace("\r\n", "\n")
}

/// The extension of the last name of a URL or of a path of the host.
fn extension(uri: &str) -> Option<&str> {
    let name = uri.split('?').next()?;
    let name = name.rsplit(['/', std::path::MAIN_SEPARATOR]).next()?;
    name.rsplit_once('.').map(|(_, ext)| ext)
}

/// The `file:` URI of an absolute path of the host (RFC 8089):
/// `file:///srv/a%20b`, `file:///C:/dir/a`.
fn file_uri(path: &std::path::Path) -> String {
    let path = path.to_str().unwrap();
    let path = match std::path::MAIN_SEPARATOR {
        '/' => path.to_owned(),
        separator => path.replace(separator, "/"),
    };
    let mut uri = String::from(if path.starts_with('/') {
        "file://"
    } else {
        "file:///"
    });
    for b in path.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b':' | b'-' | b'.' | b'_' | b'~' => {
                uri.push(b as char)
            }
            _ => uri.push_str(&format!("%{b:02X}")),
        }
    }
    uri
}

/// Open `uri` the way a tool does. No `with_playlist_uri` around it:
/// the source driver said what it opened.
fn open(ctx: &RuntimeContext, uri: &str) -> Box<dyn Demuxer> {
    let SourceOutput::Bytes(source) = ctx.sources.open(uri).expect("source") else {
        panic!("{uri}: not a byte source");
    };
    let mut input: Box<dyn ReadSeek> = Box::new(source);
    let format = ctx
        .containers
        .probe_input(&mut *input, extension(uri))
        .expect("probe");
    assert_eq!(format, "hls", "{uri}");
    ctx.containers
        .open_demuxer(&format, input, &ctx.codecs)
        .unwrap_or_else(|e| panic!("{uri}: {e}"))
}

/// A file held in memory, through the probe.
fn open_bytes(ctx: &RuntimeContext, bytes: Vec<u8>, expect: &str) -> Box<dyn Demuxer> {
    let mut input: Box<dyn ReadSeek> = Box::new(Cursor::new(bytes));
    let format = ctx
        .containers
        .probe_input(&mut *input, None)
        .expect("probe");
    assert_eq!(format, expect);
    ctx.containers
        .open_demuxer(&format, input, &ctx.codecs)
        .expect("open")
}

fn fnv(bytes: impl IntoIterator<Item = u8>, mut h: u64) -> u64 {
    for b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// What one stream decodes to: its codec, and a digest of each frame.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Decoded {
    codec: String,
    frames: Vec<u64>,
}

/// Decode everything `demuxer` still has, each stream with the
/// pure-Rust decoder the registry gives.
fn decode(ctx: &RuntimeContext, demuxer: &mut dyn Demuxer) -> Vec<Decoded> {
    let prefs = CodecPreferences {
        no_hardware: true,
        ..Default::default()
    };
    let streams = demuxer.streams().to_vec();
    let mut decoders: Vec<_> = streams
        .iter()
        .map(|s| make_decoder_with(&ctx.codecs, &s.params, &prefs).expect("decoder"))
        .collect();
    let mut out: Vec<Decoded> = streams
        .iter()
        .map(|s| Decoded {
            codec: s.params.codec_id.as_str().to_owned(),
            frames: Vec::new(),
        })
        .collect();
    let mut drain = |i: usize, decoders: &mut Vec<Box<dyn oxideav_core::Decoder>>| loop {
        match oxideav_tests::receive_media(&mut *decoders[i]) {
            Ok(Frame::Video(v)) => {
                let h = v
                    .planes
                    .iter()
                    .fold(0xcbf2_9ce4_8422_2325, |h, p| fnv(p.data.iter().copied(), h));
                out[i].frames.push(h);
            }
            Ok(Frame::Audio(a)) => {
                let h = a
                    .data
                    .iter()
                    .fold(0xcbf2_9ce4_8422_2325, |h, p| fnv(p.iter().copied(), h));
                out[i].frames.push(h);
            }
            Ok(_) => {}
            Err(Error::NeedMore | Error::Eof) => break,
            Err(e) => panic!("stream {i}: decode: {e}"),
        }
    };
    loop {
        match demuxer.next_packet() {
            Ok(p) => {
                let i = p.stream_index as usize;
                decoders[i].send_packet(&p).expect("send");
                drain(i, &mut decoders);
            }
            Err(Error::Eof) => break,
            Err(e) => panic!("demux: {e}"),
        }
    }
    for i in 0..decoders.len() {
        decoders[i].flush().expect("flush");
        drain(i, &mut decoders);
    }
    out
}

fn joined(parts: &[&str]) -> Vec<u8> {
    parts.iter().flat_map(|p| fixture(p)).collect()
}

/// The higher variant of the fragmented-MP4 ladder and its audio
/// rendition, each as one file.
fn fmp4_reference(ctx: &RuntimeContext) -> Vec<Decoded> {
    let video = joined(&[
        "fmp4/init_high.mp4",
        "fmp4/high_0.m4s",
        "fmp4/high_1.m4s",
        "fmp4/high_2.m4s",
        "fmp4/high_3.m4s",
    ]);
    let audio = joined(&[
        "fmp4/init_audio.mp4",
        "fmp4/audio_0.m4s",
        "fmp4/audio_1.m4s",
        "fmp4/audio_2.m4s",
        "fmp4/audio_3.m4s",
        "fmp4/audio_4.m4s",
    ]);
    let mut out = decode(ctx, &mut *open_bytes(ctx, video, "mp4"));
    out.extend(decode(ctx, &mut *open_bytes(ctx, audio, "mp4")));
    assert_eq!(out.len(), 2);
    assert_eq!((out[0].codec.as_str(), out[0].frames.len()), ("h264", 20));
    assert_eq!(out[1].codec, "aac");
    assert!(
        out[1].frames.len() > 80,
        "{} audio frames",
        out[1].frames.len()
    );
    out
}

/// The transport stream segments end to end.
fn ts_reference(ctx: &RuntimeContext) -> Vec<Decoded> {
    let file = joined(&["ts/s0.ts", "ts/s1.ts", "ts/s2.ts", "ts/s3.ts"]);
    let out = decode(ctx, &mut *open_bytes(ctx, file, "mpegts"));
    assert_eq!(out.len(), 2);
    assert_eq!((out[0].codec.as_str(), out[0].frames.len()), ("h264", 20));
    assert_eq!(out[1].codec, "aac");
    out
}

#[test]
fn a_playlist_is_told_by_its_content_and_by_its_name() {
    let ctx = context();
    assert_eq!(ctx.containers.container_for_extension("m3u8"), Some("hls"));

    // By content, under a name that says nothing.
    let dir = std::env::temp_dir().join(format!("oxideav-hls-probe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["s0.ts", "s1.ts", "s2.ts", "s3.ts"] {
        std::fs::write(dir.join(name), fixture(&format!("ts/{name}"))).unwrap();
    }
    std::fs::write(dir.join("stream"), fixture("ts/media.m3u8")).unwrap();
    let unnamed = dir.join("stream").to_str().unwrap().to_owned();
    assert_eq!(extension(&unnamed), None);
    let mut demuxer = open(&ctx, &unnamed);
    assert_eq!(decode(&ctx, &mut *demuxer), ts_reference(&ctx));
    // The same file named by its URI, and with the line ends a text
    // checkout on Windows gives a playlist.
    let by_uri = file_uri(&dir.join("stream"));
    assert!(by_uri.starts_with("file:///"), "{by_uri}");
    let mut demuxer = open(&ctx, &by_uri);
    assert_eq!(decode(&ctx, &mut *demuxer), ts_reference(&ctx));
    let cr_lf = fixture_text("ts/media.m3u8").replace('\n', "\r\n");
    assert!(cr_lf.starts_with("#EXTM3U\r\n"));
    std::fs::write(dir.join("stream"), cr_lf).unwrap();
    let mut demuxer = open(&ctx, &unnamed);
    assert_eq!(decode(&ctx, &mut *demuxer), ts_reference(&ctx));
    std::fs::remove_dir_all(&dir).unwrap();

    // Named relative to the current directory, with the separators of
    // the host and nothing else.
    let relative: PathBuf = ["..", "oxideav-hls", "tests", "fixtures", "ts", "media.m3u8"]
        .iter()
        .collect();
    let mut demuxer = open(&ctx, relative.to_str().unwrap());
    assert_eq!(decode(&ctx, &mut *demuxer), ts_reference(&ctx));

    // By name and content; what a probe prints is read off these.
    let master = local("fmp4/master.m3u8");
    let demuxer = open(&ctx, &master);
    assert_eq!(demuxer.format_name(), "hls");
    assert_eq!(demuxer.duration_micros(), Some(4_000_000));
    let streams = demuxer.streams();
    assert_eq!(streams.len(), 2);
    let (video, audio) = (&streams[0].params, &streams[1].params);
    assert_eq!(video.codec_id.as_str(), "h264");
    assert_eq!((video.width, video.height), (Some(96), Some(72)));
    assert_eq!(audio.codec_id.as_str(), "aac");
    assert_eq!((audio.sample_rate, audio.channels), (Some(22_050), Some(1)));

    // An explicit scope around the open gives the same.
    let SourceOutput::Bytes(source) = ctx.sources.open(&master).unwrap() else {
        panic!("not a byte source");
    };
    let scoped = hls_input::opening(&master, || {
        ctx.containers
            .open_demuxer("hls", Box::new(source), &ctx.codecs)
    })
    .unwrap();
    assert_eq!(scoped.streams().len(), 2);
}

#[test]
fn a_ladder_decodes_to_what_its_segments_joined_decode_to() {
    let ctx = context();
    // Fragmented MP4, the audio in a rendition of its own.
    let hls = decode(&ctx, &mut *open(&ctx, &local("fmp4/master.m3u8")));
    assert_eq!(hls, fmp4_reference(&ctx));
    // A media playlist of transport stream segments.
    let ts = ts_reference(&ctx);
    assert_eq!(decode(&ctx, &mut *open(&ctx, &local("ts/media.m3u8"))), ts);
    // The same segments addressed as byte ranges of one file do not
    // exist on disk (`range_ts` keeps its playlist only); the
    // fragmented-MP4 single file does.
    let ranged = decode(&ctx, &mut *open(&ctx, &local("range_fmp4/media.m3u8")));
    assert_eq!(ranged.len(), 2);
    assert_eq!(ranged[0].frames.len(), 20);
}

#[test]
fn aes_128_segments_decode_to_the_clear_ones() {
    let ctx = context();
    let clear = ts_reference(&ctx);
    assert_eq!(
        decode(&ctx, &mut *open(&ctx, &local("aes/media.m3u8"))),
        clear
    );
}

#[test]
fn a_seek_by_time_lands_on_the_segment_holding_it() {
    let ctx = context();
    let reference = fmp4_reference(&ctx);
    let mut demuxer = open(&ctx, &local("fmp4/master.m3u8"));
    let video = demuxer.streams()[0].clone();
    // 2.3 s in: the third one-second segment, five pictures a second.
    let first = loop {
        let p = demuxer.next_packet().expect("packet");
        if p.stream_index == 0 {
            break p.pts.expect("pts");
        }
    };
    let target = first + video.time_base.ticks_of(2.3);
    let landed = demuxer.seek_to(0, target).expect("seek");
    assert_eq!(landed, first + video.time_base.ticks_of(2.0));
    let packet = demuxer.next_packet().expect("packet");
    assert!(packet.flags.keyframe, "a segment starts on a key frame");
    // Read on from there: the pictures of the last two segments, and
    // the sound from the audio segment holding that time.
    let mut demuxer = open(&ctx, &local("fmp4/master.m3u8"));
    demuxer.seek_to(0, target).expect("seek");
    let tail = decode(&ctx, &mut *demuxer);
    assert_eq!(tail[0].frames, reference[0].frames[10..]);
    let heard = tail[1].frames.len();
    assert!(
        heard > 20 && heard < reference[1].frames.len() * 2 / 3,
        "{heard} of {} audio frames",
        reference[1].frames.len()
    );
    // An AAC frame overlaps the one before it, so the first frames
    // after a jump differ; from there on they are those of the file.
    let settled = &tail[1].frames[2..];
    assert!(reference[1].frames.ends_with(settled));

    // Back to the start: everything again.
    demuxer.seek_to(0, first).expect("seek back");
    assert_eq!(decode(&ctx, &mut *demuxer)[0].frames, reference[0].frames);
}

#[test]
fn over_http_with_plain_gets() {
    let ctx = context();
    let server = FixtureServer::start(fixtures());
    let fmp4 = fmp4_reference(&ctx);
    let ts = ts_reference(&ctx);

    // A server that refuses HEAD and ignores Range, as one that
    // generates what it serves does: every resource is one GET.
    let hls = decode(
        &ctx,
        &mut *open(&ctx, &server.url("/plain/fmp4/master.m3u8")),
    );
    assert_eq!(hls, fmp4);
    let seen = server.seen();
    assert!(seen.iter().all(|r| r.method == "GET"), "{seen:#?}");
    assert!(seen.iter().all(|r| r.range.is_none()), "{seen:#?}");
    let asked = |path: &str| seen.iter().filter(|r| r.path == path).count();
    assert_eq!(asked("/plain/fmp4/master.m3u8"), 1);
    assert_eq!(asked("/plain/fmp4/high.m3u8"), 1);
    assert_eq!(asked("/plain/fmp4/audio.m3u8"), 1);
    assert_eq!(asked("/plain/fmp4/init_high.mp4"), 1);
    assert_eq!(asked("/plain/fmp4/high_3.m4s"), 1);
    assert_eq!(asked("/plain/fmp4/audio_4.m4s"), 1);
    // The lower variant was never touched.
    assert_eq!(
        asked("/plain/fmp4/low.m3u8") + asked("/plain/fmp4/init_low.mp4"),
        0
    );

    // Transport stream; and AES-128, the key fetched once.
    server.clear_seen();
    assert_eq!(
        decode(&ctx, &mut *open(&ctx, &server.url("/plain/ts/media.m3u8"))),
        ts
    );
    assert_eq!(
        decode(&ctx, &mut *open(&ctx, &server.url("/plain/aes/media.m3u8"))),
        ts
    );
    let keys = server
        .seen()
        .iter()
        .filter(|r| r.path == "/plain/aes/key.bin")
        .count();
    assert_eq!(keys, 1);

    // Byte-range segments: cut out of the whole file by a server that
    // ignores Range, asked for exactly from one that honours it.
    let local_ranged = decode(&ctx, &mut *open(&ctx, &local("range_fmp4/media.m3u8")));
    let ignored = decode(
        &ctx,
        &mut *open(&ctx, &server.url("/plain/range_fmp4/media.m3u8")),
    );
    assert_eq!(ignored, local_ranged);
    server.clear_seen();
    let honoured = decode(
        &ctx,
        &mut *open(&ctx, &server.url("/ranged/range_fmp4/media.m3u8")),
    );
    assert_eq!(honoured, local_ranged);
    let seen = server.seen();
    let ranges: Vec<&str> = seen
        .iter()
        .filter(|r| r.path == "/ranged/range_fmp4/media.m4s")
        .map(|r| r.range.as_deref().expect("a Range field"))
        .collect();
    // The initialization section, then the first segment (the lines
    // of the playlist: BYTERANGE="1336@0", 4015@1336).
    assert_eq!(
        ranges[..2],
        ["bytes=0-1335", "bytes=1336-5350"],
        "{ranges:?}"
    );
    assert!(seen.iter().all(|r| r.method == "GET"), "{seen:#?}");
}

#[test]
fn over_http_a_redirected_playlist_is_read_where_it_was_found() {
    let ctx = context();
    let server = FixtureServer::start(fixtures());
    let fmp4 = fmp4_reference(&ctx);

    // The Multivariant Playlist is redirected; what it names is next
    // to the place it was found.
    let hls = decode(
        &ctx,
        &mut *open(&ctx, &server.url("/moved/fmp4/master.m3u8")),
    );
    assert_eq!(hls, fmp4);
    let paths: Vec<String> = server.seen().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths[..2],
        ["/moved/fmp4/master.m3u8", "/plain/fmp4/master.m3u8"]
    );
    assert!(
        paths[2..].iter().all(|p| p.starts_with("/plain/fmp4/")),
        "{paths:?}"
    );

    // The same under a scope naming the URI that was asked for.
    let uri = server.url("/moved/fmp4/master.m3u8");
    let SourceOutput::Bytes(source) = ctx.sources.open(&uri).unwrap() else {
        panic!("not a byte source");
    };
    let mut scoped = hls_input::opening(&uri, || {
        ctx.containers
            .open_demuxer("hls", Box::new(source), &ctx.codecs)
    })
    .unwrap();
    assert_eq!(decode(&ctx, &mut *scoped), fmp4);

    // A URL with no name to go by, on a server with no HEAD: told a
    // playlist by its content, and read from where the redirect led.
    server.set_entry("/plain/fmp4/master.m3u8");
    server.clear_seen();
    let hls = decode(&ctx, &mut *open(&ctx, &server.url("/play?v=1")));
    assert_eq!(hls, fmp4);
    let seen = server.seen();
    assert_eq!(
        (seen[0].method.as_str(), seen[0].path.as_str()),
        ("HEAD", "/play")
    );
    assert!(seen[1..].iter().all(|r| r.method == "GET"), "{seen:#?}");
    assert!(seen.iter().any(|r| r.path == "/plain/fmp4/high_3.m4s"));

    // A media file on that kind of server is still refused, with the
    // source driver's own reason.
    let error = ctx
        .sources
        .open(&server.url("/plain/fmp4/init_high.mp4"))
        .err()
        .unwrap();
    assert!(error.to_string().contains("HEAD"), "{error}");
    // A redirected media file on a file host opens as before.
    assert!(ctx.sources.open(&server.url("/ranged/ts/s0.ts")).is_ok());
}

#[test]
fn a_live_playlist_over_http_has_no_duration_and_is_followed_to_its_end() {
    let ctx = context();
    let server = FixtureServer::start(fixtures());
    // The transport stream playlist, growing: three segments first,
    // then the fourth and the end tag.
    let full = fixture_text("ts/media.m3u8");
    assert!(full.contains("#EXT-X-PLAYLIST-TYPE:VOD\n") && full.contains("#EXT-X-ENDLIST\n"));
    let full = full.replace("#EXT-X-PLAYLIST-TYPE:VOD\n", "");
    let early = full
        .replace("#EXTINF:1.000000,\ns3.ts\n", "")
        .replace("#EXT-X-ENDLIST\n", "");
    assert!(early.contains("s2.ts") && !early.contains("s3.ts") && !early.contains("ENDLIST"));
    server.set_versions(
        "/plain/ts/live.m3u8",
        vec![early.into_bytes(), full.into_bytes()],
    );
    let mut demuxer = open(&ctx, &server.url("/plain/ts/live.m3u8"));
    assert_eq!(
        demuxer.duration_micros(),
        None,
        "a live stream has no duration"
    );
    assert!(demuxer.streams().iter().all(|s| s.duration.is_none()));
    // Three target durations from the end of a three-second window is
    // its start: all of it is played, the reload included.
    let began = std::time::Instant::now();
    assert_eq!(decode(&ctx, &mut *demuxer), ts_reference(&ctx));
    assert!(began.elapsed() < std::time::Duration::from_secs(20));
    let loads = server
        .seen()
        .iter()
        .filter(|r| r.path == "/plain/ts/live.m3u8")
        .count();
    assert!(loads >= 2, "the playlist was loaded again ({loads})");
}
