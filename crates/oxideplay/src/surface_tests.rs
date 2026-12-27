//! Surface pictures through the real executor, [`ChannelSink`] and
//! [`PlayerEngine`]: who gets them, what becomes of one nobody asked
//! for, how many are held at a time, and that every decoder buffer is
//! given back — at a seek and at the end.
//!
//! The decoder is the scripted one of [`crate::test_media`], whose
//! buffers are counted; the screen is a driver that records what it is
//! shown and how. No window, no hardware, and no assumption about how
//! fast the machine is beyond a generous limit on the whole run.

use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxideav::Registries;
use oxideav::pipeline::{CodecPreferences, Executor, Job, make_decoder_with};
use oxideav_core::{
    AudioFrame, CodecParameters, Decoder, Error, Frame, Result, SurfaceFrame, SurfaceKind,
    VideoFrame,
};

use crate::driver::{OutputDriver, PlayerEvent, Shown};
use crate::drivers::engine::{Composite, VideoEngine};
use crate::engine::{EngineMsg, PlayerEngine};
use crate::hwaccel::{self, HwAccel};
use crate::job_sink::ChannelSink;
use crate::media_controls::{NoopMediaControls, TrackInfo};
use crate::surfaces::{self, CHANNEL_SURFACES, Gate, Picture};
use crate::test_media::{self, Ledger, PICTURE, SCRIPT_BUFFER, Script, picture_bytes};

/// How a picture reached the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    Memory,
    Surface,
}

#[derive(Default)]
struct Log {
    /// Timestamp, path and — for a picture in memory — bytes of every
    /// picture shown.
    shown: Vec<(i64, How, Vec<u8>)>,
    /// Buffers that were out each time a picture was shown.
    live: Vec<Vec<i64>>,
    events: VecDeque<Step>,
}

type Step = (Box<dyn Fn(&Log) -> bool + Send>, PlayerEvent);

struct Screen {
    log: Arc<Mutex<Log>>,
    ledger: Arc<Mutex<Ledger>>,
    takes: Vec<SurfaceKind>,
    since: Instant,
}

impl Screen {
    fn record(&mut self, pts: Option<i64>, how: How, bytes: Vec<u8>) {
        let live = self.ledger.lock().unwrap().live.iter().copied().collect();
        let mut log = self.log.lock().unwrap();
        log.shown.push((pts.unwrap_or(-1), how, bytes));
        log.live.push(live);
    }
}

impl OutputDriver for Screen {
    fn present_video(&mut self, frame: &VideoFrame) -> Result<()> {
        self.record(frame.pts, How::Memory, frame.planes[0].data.clone());
        Ok(())
    }
    fn accepted_surfaces(&self) -> Vec<SurfaceKind> {
        self.takes.clone()
    }
    fn present_surface(&mut self, surface: &SurfaceFrame) -> Result<Option<Shown>> {
        assert!(
            self.takes.contains(&surface.kind()),
            "shown a surface it never asked for"
        );
        self.record(surface.pts, How::Surface, Vec::new());
        Ok(Some(Shown::InPlace))
    }
    fn queue_audio(&mut self, _: &AudioFrame) -> Result<()> {
        Ok(())
    }
    fn poll_events(&mut self) -> Vec<PlayerEvent> {
        let mut log = self.log.lock().unwrap();
        if log.events.front().is_some_and(|(cond, _)| cond(&log)) {
            log.events
                .pop_front()
                .map(|(_, ev)| ev)
                .into_iter()
                .collect()
        } else {
            Vec::new()
        }
    }
    fn master_clock_pos(&self) -> Duration {
        self.since.elapsed()
    }
    fn set_paused(&mut self, _: bool) {}
    fn set_volume(&mut self, _: f32) {}
}

struct Played {
    shown: Vec<(i64, How, Vec<u8>)>,
    live: Vec<Vec<i64>>,
    ledger: Arc<Mutex<Ledger>>,
}

/// Play `pictures` pictures of scripted video. `asks`: the sink asks the
/// decoder for its buffers. `takes`: the screen draws from them.
/// `pinned`: bytes each buffer says it pins.
fn play(
    name: &str,
    pictures: i64,
    (asks, takes): (bool, bool),
    pinned: usize,
    events: Vec<Step>,
) -> Played {
    let (id, ledger) = test_media::new_ledger();
    let path = Script {
        video: Some((0, pictures)),
        gop: 25,
        buffers: Some((id, pinned)),
        ..Default::default()
    }
    .write(name);
    let log = Arc::new(Mutex::new(Log {
        events: events.into(),
        ..Default::default()
    }));
    let screen = Screen {
        log: log.clone(),
        ledger: ledger.clone(),
        takes: if takes {
            vec![SCRIPT_BUFFER]
        } else {
            Vec::new()
        },
        since: Instant::now(),
    };
    let (done_tx, done_rx) = mpsc::channel();
    let job = serde_json::json!({ "@display": { "video": [{ "from": path }] } });
    std::thread::spawn(move || {
        let mut reg = Registries::new();
        oxideav_meta::register_all(&mut reg);
        test_media::register(&mut reg);
        let job = Job::from_json(&job.to_string()).expect("job");
        let (tx, rx) = mpsc::sync_channel::<EngineMsg>(32);
        let gate = Gate::new(CHANNEL_SURFACES);
        let kinds = if asks {
            vec![SCRIPT_BUFFER]
        } else {
            Vec::new()
        };
        let sink = ChannelSink::new(tx).with_surfaces(kinds, gate.clone());
        let handle = Executor::new(&job, &reg)
            .with_codec_preferences(CodecPreferences {
                no_hardware: true,
                ..Default::default()
            })
            .with_sink_override("@display", Box::new(sink))
            .with_threads(2)
            .spawn()
            .expect("spawn");
        let streams = crate::wait_for_started(&rx).expect("started");
        let result = PlayerEngine::new(
            Box::new(screen),
            handle,
            rx,
            &streams,
            None,
            None,
            Box::new(NoopMediaControls),
            TrackInfo::default(),
        )
        .with_surface_gate(gate)
        .run();
        let _ = done_tx.send(result.err().map(|e| e.to_string()));
    });
    let error = done_rx
        .recv_timeout(Duration::from_secs(120))
        .expect("the player did not finish");
    let _ = std::fs::remove_file(path);
    assert_eq!(error, None);
    let mut log = log.lock().unwrap();
    Played {
        shown: std::mem::take(&mut log.shown),
        live: std::mem::take(&mut log.live),
        ledger,
    }
}

fn assert_played_to_the_end(p: &Played, pictures: i64) {
    let pts: Vec<i64> = p.shown.iter().map(|s| s.0).collect();
    assert!(pts.is_sorted(), "pictures out of order: {pts:?}");
    // The first pictures may be dropped as late on a loaded machine; the
    // last one is shown whatever happens.
    assert_eq!(pts.last(), Some(&((pictures - 1) * PICTURE)), "{pts:?}");
}

#[test]
fn a_screen_that_asked_is_shown_the_decoders_buffers() {
    let p = play("asked", 50, (true, true), 0, Vec::new());
    assert_played_to_the_end(&p, 50);
    assert!(p.shown.iter().all(|s| s.1 == How::Surface));
    let ledger = p.ledger.lock().unwrap();
    assert_eq!(ledger.created, 50);
    assert_eq!(ledger.read_backs, 0, "a picture was copied");
    // The engine is gone: so is every buffer.
    assert!(ledger.live.is_empty(), "leaked: {:?}", ledger.live);
}

#[test]
fn a_surface_the_screen_does_not_take_is_read_back_not_dropped() {
    // The sink asked (the command line named a GPU output), the screen
    // that came up draws from memory only.
    let converted = play("converted", 50, (true, false), 0, Vec::new());
    assert_played_to_the_end(&converted, 50);
    {
        let ledger = converted.ledger.lock().unwrap();
        assert_eq!(ledger.created, 50);
        assert_eq!(ledger.read_backs, 50, "every one arrives in memory");
        assert!(ledger.live.is_empty(), "leaked: {:?}", ledger.live);
    }
    // Nobody asked: the decoder never hands a buffer out.
    let memory = play("memory", 50, (false, false), 0, Vec::new());
    assert_played_to_the_end(&memory, 50);
    assert_eq!(memory.ledger.lock().unwrap().created, 0);

    // Either way the screen is shown the same pictures, byte for byte.
    for played in [&converted, &memory] {
        for (pts, how, bytes) in &played.shown {
            assert_eq!(*how, How::Memory);
            assert_eq!(bytes, &picture_bytes(*pts), "picture at {pts}");
        }
    }
    // (Which of them were dropped as late may differ between two runs.)
    assert_eq!(converted.shown.last(), memory.shown.last());
}

#[test]
fn a_screen_that_would_take_them_is_not_sent_any_unasked() {
    // `--surfaces=off`: the screen could, the sink does not ask.
    let p = play("off", 50, (false, true), 0, Vec::new());
    assert_played_to_the_end(&p, 50);
    assert!(p.shown.iter().all(|s| s.1 == How::Memory));
    assert_eq!(p.ledger.lock().unwrap().created, 0);
}

#[test]
fn held_surfaces_are_counted_against_the_queue_budget() {
    // 64 MiB a buffer: the 512 MiB of the queue are 8 of them. With the
    // four the channel admits, the four of the executor's queues, the
    // one each of the decoder, the sink and the screen have in hand,
    // that is 19 out at a time — of the 100 the decoder would otherwise
    // run ahead with.
    let p = play("budget", 100, (true, true), 64 << 20, Vec::new());
    assert_played_to_the_end(&p, 100);
    let ledger = p.ledger.lock().unwrap();
    assert_eq!(ledger.created, 100);
    assert!(
        (8..=19).contains(&ledger.peak),
        "{} buffers out at a time",
        ledger.peak
    );
    assert!(ledger.live.is_empty(), "leaked: {:?}", ledger.live);
    drop(ledger);

    // Small buffers fill the queue to its depth in pictures instead.
    let p = play("depth", 100, (true, true), 1 << 10, Vec::new());
    let peak = p.ledger.lock().unwrap().peak;
    assert!(peak > 19, "{peak} buffers out at a time");
}

#[test]
fn a_surface_of_unknown_size_counts_as_a_picture_of_the_stream() {
    let unknown = |frame: Frame| match frame {
        Frame::Surface(s) => Picture::Surface(s),
        _ => unreachable!(),
    };
    let mut reg = Registries::new();
    test_media::register(&mut reg);
    let decoder = |pinned: usize| {
        let mut params = CodecParameters::video(oxideav_core::CodecId::new("script_video"))
            .with_accepted_surfaces([SCRIPT_BUFFER]);
        params.width = Some(2);
        params.options.insert("ledger", "0");
        params.options.insert("pinned", pinned.to_string());
        let mut d =
            make_decoder_with(&reg.codecs, &params, &CodecPreferences::default()).expect("decoder");
        d.send_packet(&oxideav_core::Packet {
            stream_index: 0,
            time_base: oxideav_core::TimeBase::MILLIS,
            pts: Some(0),
            dts: Some(0),
            duration: Some(PICTURE),
            flags: oxideav_core::packet::PacketFlags {
                keyframe: true,
                ..Default::default()
            },
            data: vec![0; 8],
        })
        .expect("send");
        unknown(d.receive_frame().expect("frame"))
    };
    assert_eq!(decoder(0).bytes(|| 1234), 1234);
    assert_eq!(decoder(77).bytes(|| 1234), 77);
    let memory = Picture::Memory(VideoFrame {
        pts: None,
        planes: vec![oxideav_core::VideoPlane {
            stride: 2,
            data: vec![0; 4],
        }],
    });
    assert_eq!(memory.bytes(|| 1234), 4);
}

#[test]
fn a_seek_gives_the_queued_buffers_back() {
    // Ten seconds, decoded far faster than they play: by the time a few
    // pictures are up, most of the file is queued.
    const TARGET: i64 = 8_000;
    let seek = (
        Box::new(|log: &Log| log.shown.len() >= 5) as Box<dyn Fn(&Log) -> bool + Send>,
        PlayerEvent::SeekAbsolute(Duration::from_millis(TARGET as u64)),
    );
    let p = play("seek", 250, (true, true), 1 << 10, vec![seek]);
    assert_eq!(p.shown.last().map(|s| s.0), Some(249 * PICTURE));
    let landed = (p.shown.iter())
        .position(|s| s.0 >= TARGET)
        .expect("a picture of the target");
    assert!(
        p.shown[..landed].iter().all(|s| s.0 < TARGET / 2),
        "{:?}",
        p.shown
    );
    // Before the seek, plenty of what follows was held …
    let before = &p.live[landed - 1];
    assert!(before.len() > 19, "{} buffers out", before.len());
    // … and with the first picture of the new position on screen, none
    // of the old position is: what was queued went back to the decoder.
    let after = &p.live[landed];
    assert!(
        after.iter().all(|pts| *pts >= TARGET),
        "held after the seek: {after:?}"
    );
    let ledger = p.ledger.lock().unwrap();
    assert!(ledger.live.is_empty(), "leaked: {:?}", ledger.live);
}

/// A video engine that only takes pictures in memory.
#[derive(Default)]
struct MemoryOnly(Arc<Mutex<Vec<VideoFrame>>>);

impl VideoEngine for MemoryOnly {
    fn present(&mut self, frame: &VideoFrame) -> Result<()> {
        self.0.lock().unwrap().push(frame.clone());
        Ok(())
    }
}

#[test]
fn outputs_that_need_the_bytes_ask_for_no_surface() {
    use crate::drivers::ansi::Terminal;
    use crate::drivers::hash_engines::HashVideoEngine;
    use oxideav_core::PixelFormat;
    use oxideav_pixfmt::FrameInfo;

    let hash: Box<dyn VideoEngine> = Box::new(HashVideoEngine::new());
    let ansi: Box<dyn VideoEngine> = Box::new(Terminal(FrameInfo::new(PixelFormat::Yuv420P, 2, 2)));
    for (name, engine) in [("hash", hash), ("ansi", ansi)] {
        assert!(engine.accepted_surfaces().is_empty(), "{name}");
        let driver = Composite::new(Some(engine), None);
        assert!(driver.accepted_surfaces().is_empty(), "{name}");
        // Nor does the sink ask the decoders on their behalf.
        assert!(surfaces::requested(surfaces::Surfaces::Auto, name).is_empty());
    }
    assert!(Composite::new(None, None).accepted_surfaces().is_empty());
    for vo in ["sdl2", "null", "none"] {
        assert!(surfaces::requested(surfaces::Surfaces::Auto, vo).is_empty());
    }
}

#[test]
fn an_output_handed_a_surface_anyway_shows_its_read_back() {
    let (id, ledger) = test_media::new_ledger();
    let mut reg = Registries::new();
    test_media::register(&mut reg);
    let mut params = CodecParameters::video(oxideav_core::CodecId::new("script_video"))
        .with_accepted_surfaces([SCRIPT_BUFFER]);
    params.width = Some(2);
    params.options.insert("ledger", id.to_string());
    let mut d =
        make_decoder_with(&reg.codecs, &params, &CodecPreferences::default()).expect("decoder");
    d.send_packet(&oxideav_core::Packet {
        stream_index: 0,
        time_base: oxideav_core::TimeBase::MILLIS,
        pts: Some(3 * PICTURE),
        dts: Some(3 * PICTURE),
        duration: Some(PICTURE),
        flags: oxideav_core::packet::PacketFlags {
            keyframe: true,
            ..Default::default()
        },
        data: vec![0; 8],
    })
    .expect("send");
    let Ok(Frame::Surface(surface)) = d.receive_frame() else {
        panic!("no surface");
    };
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut driver = Composite::new(Some(Box::new(MemoryOnly(shown.clone()))), None);
    assert_eq!(
        driver.present_surface(&surface).unwrap(),
        Some(Shown::Copied)
    );
    let shown = shown.lock().unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].pts, Some(3 * PICTURE));
    assert_eq!(shown[0].planes[0].data, picture_bytes(3 * PICTURE));
    // Without a video engine there is nothing to show it on.
    assert_eq!(
        Composite::new(None, None)
            .present_surface(&surface)
            .unwrap(),
        None
    );
    drop(surface);
    assert!(ledger.lock().unwrap().live.is_empty());
}

// ───────────── the decoders of this machine ─────────────

/// The H.264 clip of the command-line tests and a 10-bit HEVC one, then
/// whatever `OXIDEPLAY_TEST_CLIPS` names (MP4 files, `:` between them)
/// — for a run over real-size clips of the machine at hand.
pub(crate) fn clips() -> Vec<(String, String)> {
    let dir = env!("CARGO_MANIFEST_DIR");
    let mut clips = vec![
        (
            format!("{dir}/../oxideav-cli/tests/fixtures/h264_testsrc_128x96_25f.mp4"),
            "h264 8-bit".to_owned(),
        ),
        (
            format!("{dir}/tests/fixtures/hevc_main10_testsrc_320x240_12f.mp4"),
            "hevc 10-bit".to_owned(),
        ),
    ];
    let more = std::env::var("OXIDEPLAY_TEST_CLIPS").unwrap_or_default();
    for path in more.split(':').filter(|p| !p.is_empty()) {
        let name = path.rsplit('/').next().unwrap_or(path);
        clips.push((path.to_owned(), name.to_owned()));
    }
    clips
}

/// Hand `each` every frame the decoder chosen under `mode` returns for
/// the video of `clip`, asked for the surface kinds in `asked`, with
/// the stream's parameters as that decoder states them. `Err` is the
/// typed refusal of a host that cannot decode the clip at all in that
/// mode, or whatever `each` returns.
pub(crate) fn decode_each(
    clip: &str,
    mode: HwAccel,
    asked: &[SurfaceKind],
    mut each: impl FnMut(Frame, &CodecParameters) -> Result<()>,
) -> Result<()> {
    use oxideav_core::ReadSeek;
    let mut reg = Registries::new();
    oxideav_meta::register_all(&mut reg);
    let prefs = hwaccel::codec_preferences(&mut reg.codecs, mode);
    let mut file: Box<dyn ReadSeek> = Box::new(std::fs::File::open(clip).expect("clip"));
    let format = reg.containers.probe_input(&mut *file, Some("mp4"))?;
    let mut demuxer = reg.containers.open_demuxer(&format, file, &reg.codecs)?;
    let stream = (demuxer.streams().iter())
        .find(|s| s.params.media_type == oxideav_core::MediaType::Video)
        .expect("a video stream")
        .clone();
    let params = stream
        .params
        .clone()
        .with_accepted_surfaces(asked.iter().copied());
    let mut d = make_decoder_with(&reg.codecs, &params, &prefs)?;
    let mut shape: Option<CodecParameters> = None;
    let mut drain = |d: &mut dyn Decoder| -> Result<()> {
        loop {
            match d.receive_frame() {
                Ok(f) if f.stream_params().is_some() => shape = None,
                Ok(f) => {
                    let shape = shape.get_or_insert_with(|| {
                        let mut shape = params.clone();
                        if let Some(out) = d.output_params() {
                            shape.merge_output_params(&out);
                        }
                        shape
                    });
                    each(f, shape)?;
                }
                Err(Error::NeedMore) | Err(Error::Eof) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    };
    loop {
        match demuxer.next_packet() {
            Ok(p) if p.stream_index == stream.index => {
                d.send_packet(&p)?;
                drain(&mut *d)?;
            }
            Ok(_) => {}
            Err(Error::Eof) => break,
            Err(e) => return Err(e),
        }
    }
    d.flush()?;
    drain(&mut *d)
}

/// A hardware decoder's surface reads back as the very picture the same
/// decoder returns when nobody asks for surfaces — the bytes `--vo hash`
/// and every other output in memory are given.
///
/// A host without such a decoder (no VideoToolbox, or one that refuses
/// the clip) returns every picture in memory either way, or refuses
/// with `Unsupported`: both are what the test expects there.
#[test]
fn a_surface_reads_back_as_the_picture_the_decoder_returns_in_memory() {
    /// FNV-1a over the timestamp, the strides and the bytes of a
    /// picture: real-size clips are compared without being held.
    fn digest(frame: &VideoFrame) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut write = |bytes: &[u8]| {
            for &b in bytes {
                h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
        };
        write(&frame.pts.unwrap_or(i64::MIN).to_le_bytes());
        for plane in &frame.planes {
            write(&plane.stride.to_le_bytes());
            write(&plane.data);
        }
        h
    }
    for (clip, what) in clips() {
        for mode in [HwAccel::Auto, HwAccel::On] {
            let mut direct = Vec::new();
            let decoded = decode_each(&clip, mode, &[], |frame, _| {
                let Frame::Video(frame) = frame else {
                    panic!("{what} {mode:?}: a surface nobody asked for");
                };
                direct.push(digest(&frame));
                Ok(())
            });
            match decoded {
                Ok(()) => {}
                Err(Error::Unsupported(why)) => {
                    eprintln!("{what} {mode:?}: no decoder on this host ({why})");
                    continue;
                }
                Err(e) => panic!("{what} {mode:?}: {e}"),
            }
            assert!(!direct.is_empty(), "{what} {mode:?}: no picture");
            let (mut surfaces, mut read_back) = (0, Vec::new());
            decode_each(&clip, mode, &[surfaces::CV_PIXEL_BUFFER], |frame, _| {
                if let Frame::Surface(s) = &frame {
                    assert_eq!(s.kind(), surfaces::CV_PIXEL_BUFFER);
                    assert!(s.pinned_bytes() > 0, "{what}: a buffer of no size");
                    surfaces += 1;
                }
                let frame = frame.into_video_frame()?.expect("a picture");
                read_back.push(digest(&frame));
                Ok(())
            })
            .unwrap_or_else(|e| panic!("{what} {mode:?} with surfaces: {e}"));
            if surfaces == 0 {
                eprintln!("{what} {mode:?}: this host's decoder keeps no picture in a buffer");
            } else {
                eprintln!("{what} {mode:?}: {surfaces} surfaces read back");
            }
            assert_eq!(read_back.len(), direct.len(), "{what} {mode:?}");
            for (n, (got, want)) in read_back.iter().zip(&direct).enumerate() {
                assert_eq!(got, want, "{what} {mode:?}: picture {n} differs");
            }
        }
    }
}
