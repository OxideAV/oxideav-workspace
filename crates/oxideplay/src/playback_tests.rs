//! Real-time playback through the real executor, [`ChannelSink`] and
//! [`PlayerEngine`], against a driver whose audio device is simulated:
//! it "plays" queued samples at their own rate and its clock stops when
//! it runs dry, like the hardware ones. Pins that every stream plays to
//! its end, whatever the other one does, that a seek leaves no trace of
//! the old position, that it goes where it was sent, and that picture
//! and sound keep to their timestamps.

use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxideav::Registries;
use oxideav::pipeline::{CodecPreferences, Executor, Job};
use oxideav_core::{AudioFrame, CodecParameters, Result, VideoFrame};

use crate::driver::{OutputDriver, PlayerEvent, SeekDir};
use crate::engine::{EngineMsg, PlayerEngine};
use crate::job_sink::ChannelSink;
use crate::media_controls::{NoopMediaControls, TrackInfo};
use crate::test_media::{self, PICTURE, Script, runs};

/// Simulated device: `queued` samples, drained by the wall clock.
struct Device {
    rate: u32,
    played: f64,
    queued: f64,
    last: Instant,
    /// Seconds the device wants queued before it starts, like the 1 s
    /// preroll of the system audio engine.
    preroll: Option<f64>,
    presented: Vec<i64>,
    /// Samples dropped by each flush.
    flushed: Vec<f64>,
    paused: bool,
    /// Pictures presented while paused.
    presented_paused: Vec<i64>,
    /// The queued samples, and those played since the last flush.
    pcm: VecDeque<i16>,
    heard: Vec<i16>,
    /// Time from a sample being played to it being heard.
    latency: Duration,
    /// Since when it has had nothing left to play.
    dry_since: Option<Instant>,
    /// For each picture presented, its time and that of the sound heard
    /// at that moment, if any.
    synced: Vec<(i64, i64)>,
    /// What the player says went wrong in the end.
    error: Option<String>,
    /// What the user does, each step once its condition holds.
    events: VecDeque<Step>,
}

type Step = (Box<dyn Fn(&Device) -> bool + Send>, PlayerEvent);

fn when(cond: impl Fn(&Device) -> bool + Send + 'static, ev: PlayerEvent) -> Step {
    (Box::new(cond), ev)
}

impl Device {
    fn tick(&mut self) {
        let dt = self.last.elapsed().as_secs_f64();
        self.last = Instant::now();
        if self.preroll.is_none() && !self.paused {
            let n = (dt * f64::from(self.rate)).min(self.queued);
            self.queued -= n;
            self.played += n;
            while self.pcm.len() as f64 > self.queued {
                self.heard.extend(self.pcm.pop_front());
            }
            self.dry_since = (self.queued == 0.0).then(|| self.dry_since.unwrap_or(self.last));
        }
    }

    /// The picture on screen.
    fn picture(&self) -> i64 {
        self.presented.last().copied().unwrap_or(-1)
    }
}

struct Driver {
    device: Arc<Mutex<Device>>,
    /// Wall clock of a driver without an audio engine.
    silent_since: Option<Instant>,
}

impl OutputDriver for Driver {
    fn present_video(&mut self, frame: &VideoFrame) -> Result<()> {
        let mut d = self.device.lock().unwrap();
        let pts = frame.pts.unwrap_or(-1);
        d.tick();
        d.presented.push(pts);
        // What was played a latency ago; the end goes on being heard
        // after the queue has run dry.
        let samples = |t: Duration| (t.as_secs_f64() * f64::from(d.rate)) as usize;
        let played = d.heard.len() + d.dry_since.map_or(0, |t| samples(t.elapsed()));
        let now = played.checked_sub(samples(d.latency) + 1);
        let now = now.and_then(|n| d.heard.get(n).copied());
        if let Some((Some(sound), _)) = now.map(|v| runs(&[v])[0]) {
            d.synced.push((pts, sound));
        }
        if d.paused {
            d.presented_paused.push(pts);
        }
        Ok(())
    }
    fn queue_audio(&mut self, frame: &AudioFrame) -> Result<()> {
        let mut d = self.device.lock().unwrap();
        d.tick();
        d.queued += f64::from(frame.samples);
        let (samples, _) = frame.data[0].as_chunks::<2>();
        d.pcm.extend(samples.iter().map(|b| i16::from_le_bytes(*b)));
        if d.preroll.is_some_and(|p| d.queued >= p * f64::from(d.rate)) {
            d.preroll = None;
        }
        Ok(())
    }
    fn poll_events(&mut self) -> Vec<PlayerEvent> {
        let mut d = self.device.lock().unwrap();
        if d.events.front().is_some_and(|(cond, _)| cond(&d)) {
            d.events.pop_front().map(|(_, ev)| ev).into_iter().collect()
        } else {
            Vec::new()
        }
    }
    fn master_clock_pos(&self) -> Duration {
        if let Some(t) = self.silent_since {
            return t.elapsed();
        }
        let mut d = self.device.lock().unwrap();
        d.tick();
        Duration::from_secs_f64(d.played / f64::from(d.rate))
    }
    fn set_paused(&mut self, paused: bool) {
        let mut d = self.device.lock().unwrap();
        d.tick();
        d.paused = paused;
    }
    fn set_volume(&mut self, _vol: f32) {}
    fn audio_queue_len_samples(&self) -> u64 {
        let mut d = self.device.lock().unwrap();
        d.tick();
        d.queued as u64
    }
    fn audio_headroom_samples(&self) -> u64 {
        let d = self.device.lock().unwrap();
        (f64::from(d.rate) * 4.0 - d.queued).max(0.0) as u64
    }
    fn flush_audio(&mut self) {
        let mut d = self.device.lock().unwrap();
        d.tick();
        let dropped = std::mem::take(&mut d.queued);
        d.flushed.push(dropped);
        d.pcm.clear();
        d.heard.clear();
    }
    fn audio_latency(&self) -> Duration {
        self.device.lock().unwrap().latency
    }
    fn finish_audio_preroll(&mut self) {
        let mut d = self.device.lock().unwrap();
        d.tick();
        d.preroll = None;
    }
    fn set_source_audio_params(&mut self, p: &CodecParameters) {
        self.device.lock().unwrap().rate = p.sample_rate.unwrap_or(48_000);
    }
}

/// Run `job` to its end and return the device's log. Panics when the
/// player is still going after `limit`. `seek`: jump there once that
/// many samples are queued.
fn play(job: serde_json::Value, seek: Option<(f64, Duration)>, limit: Duration) -> Device {
    let events = seek.map(|(depth, target)| {
        when(
            move |d| d.queued >= depth,
            PlayerEvent::SeekAbsolute(target),
        )
    });
    play_with(job, events.into_iter().collect(), limit)
}

fn play_with(job: serde_json::Value, events: Vec<Step>, limit: Duration) -> Device {
    let d = play_late(job, events, Duration::ZERO, limit);
    assert_eq!(d.error, None);
    d
}

/// `latency`: that of the device.
fn play_late(
    job: serde_json::Value,
    events: Vec<Step>,
    latency: Duration,
    limit: Duration,
) -> Device {
    let has_audio = job["@display"].get("audio").is_some();
    let device = Arc::new(Mutex::new(Device {
        rate: 48_000,
        played: 0.0,
        queued: 0.0,
        last: Instant::now(),
        preroll: Some(1.0),
        presented: Vec::new(),
        flushed: Vec::new(),
        paused: false,
        presented_paused: Vec::new(),
        pcm: VecDeque::new(),
        heard: Vec::new(),
        latency,
        dry_since: None,
        synced: Vec::new(),
        error: None,
        events: events.into(),
    }));
    let log = device.clone();
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reg = Registries::new();
        oxideav_meta::register_all(&mut reg);
        test_media::register(&mut reg);
        crate::hls_input::install(&mut reg, Default::default());
        let job = Job::from_json(&job.to_string()).expect("job");
        let (tx, rx) = mpsc::sync_channel::<EngineMsg>(32);
        let handle = Executor::new(&job, &reg)
            .with_codec_preferences(CodecPreferences {
                no_hardware: true,
                ..Default::default()
            })
            .with_sink_override("@display", Box::new(ChannelSink::new(tx)))
            .with_threads(2)
            .spawn()
            .expect("spawn");
        let streams = crate::wait_for_started(&rx).expect("started");
        let driver = Driver {
            device,
            silent_since: (!has_audio).then(Instant::now),
        };
        let result = PlayerEngine::new(
            Box::new(driver),
            handle,
            rx,
            &streams,
            None,
            None,
            Box::new(NoopMediaControls),
            TrackInfo::default(),
        )
        .run();
        let _ = done_tx.send(result.err().map(|e| e.to_string()));
    });
    let Ok(error) = done_rx.recv_timeout(limit) else {
        let up = log.lock().unwrap().presented.len();
        panic!("the player did not finish: {up} pictures up");
    };
    let mut d = Arc::try_unwrap(log)
        .unwrap_or_else(|_| panic!("driver still alive"))
        .into_inner()
        .unwrap();
    d.error = error;
    d
}

/// 25 pictures of H.264 at 25 fps, no audio.
fn clip() -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../oxideav-cli/tests/fixtures/h264_testsrc_128x96_25f.mp4")
        .to_str()
        .unwrap()
        .to_owned()
}

/// Write `secs` of 48 kHz mono silence as a WAV file.
fn silence(name: &str, secs: f64) -> String {
    let path = std::env::temp_dir().join(format!("oxideplay-{}-{name}.wav", std::process::id()));
    let data = (secs * 48_000.0) as u32 * 2;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&96_000u32.to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data");
    wav.extend_from_slice(&data.to_le_bytes());
    wav.resize(44 + data as usize, 0);
    std::fs::write(&path, wav).expect("write wav");
    path.to_str().unwrap().to_owned()
}

fn job(video: Option<&str>, audio: Option<&str>) -> serde_json::Value {
    let mut display = serde_json::Map::new();
    for (kind, uri) in [("video", video), ("audio", audio)] {
        if let Some(uri) = uri {
            display.insert(kind.into(), serde_json::json!([{ "from": uri }]));
        }
    }
    serde_json::json!({ "@display": display })
}

fn assert_ascending(pts: &[i64]) {
    assert!(pts.is_sorted(), "pictures out of order: {pts:?}");
}

#[test]
fn a_silent_clip_plays_to_its_last_picture() {
    let d = play(job(Some(&clip()), None), None, Duration::from_secs(30));
    let last = *d.presented.last().expect("pictures");
    assert_ascending(&d.presented);
    // The first pictures may be late on a loaded machine; the end of
    // the clip has no excuse.
    let step = d.presented.windows(2).map(|w| w[1] - w[0]).min().unwrap();
    assert_eq!(last, 24 * step, "{:?}", d.presented);
}

#[test]
fn video_outlives_a_shorter_audio_track() {
    // Under the device's preroll, so it would not even start by itself.
    let wav = silence("short", 0.3);
    let d = play(
        job(Some(&clip()), Some(&wav)),
        None,
        Duration::from_secs(30),
    );
    let _ = std::fs::remove_file(wav);
    assert_ascending(&d.presented);
    let step = d.presented.windows(2).map(|w| w[1] - w[0]).min().unwrap();
    assert_eq!(*d.presented.last().unwrap(), 24 * step);
    assert!(d.played >= 0.29 * 48_000.0, "audio played: {}", d.played);
}

#[test]
fn a_sound_shorter_than_the_preroll_is_played() {
    let wav = silence("blip", 0.2);
    let d = play(job(None, Some(&wav)), None, Duration::from_secs(30));
    let _ = std::fs::remove_file(wav);
    assert!(d.played >= 0.19 * 48_000.0, "audio played: {}", d.played);
}

#[test]
fn a_seek_drops_the_audio_queued_before_it() {
    let wav = silence("long", 30.0);
    let d = play(
        job(None, Some(&wav)),
        Some((3.0 * 48_000.0, Duration::from_secs(29))),
        Duration::from_secs(20),
    );
    let _ = std::fs::remove_file(wav);
    // Three seconds were queued when the seek landed. They are gone:
    // what played is the little before the seek and the last second.
    assert_eq!(d.flushed.len(), 1);
    assert!(d.flushed[0] > 2.5 * 48_000.0, "{:?}", d.flushed);
    assert!(d.played < 2.5 * 48_000.0, "played {} samples", d.played);
    assert!(d.played >= 0.9 * 48_000.0, "played {} samples", d.played);
}

/// Play the tracks of `script` until the user quits or it ends.
fn play_script(name: &str, script: &Script, events: Vec<Step>) -> Device {
    let d = play_script_late(name, script, events, Duration::ZERO);
    assert_eq!(d.error, None);
    d
}

fn play_script_late(name: &str, script: &Script, events: Vec<Step>, latency: Duration) -> Device {
    let path = script.write(name);
    let video = script.video.map(|_| path.as_str());
    let audio = (!script.audio.is_empty()).then_some(path.as_str());
    let limit = Duration::from_secs(30);
    let d = play_late(job(video, audio), events, latency, limit);
    let _ = std::fs::remove_file(path);
    d
}

const fn ms(ms: i64) -> Duration {
    Duration::from_millis(ms as u64)
}

/// A minute of picture and sound, with a key frame every ten seconds.
fn minute() -> Script {
    Script {
        video: Some((0, 1500)),
        gop: 250,
        video_first: true,
        audio: vec![(0, 60_000)],
        ..Default::default()
    }
}

#[test]
fn a_seek_resumes_at_its_target() {
    // Seven seconds past a key frame, and between two pictures.
    let d = play_script(
        "target",
        &minute(),
        vec![
            when(
                |d| d.picture() >= 200,
                PlayerEvent::SeekAbsolute(ms(17_050)),
            ),
            when(|d| d.picture() >= 17_400, PlayerEvent::Quit),
        ],
    );
    let after = d.presented.iter().position(|&p| p > 10_000).unwrap();
    // Not one of the 176 pictures on the way was shown...
    assert!(d.presented[after - 1] < 2_000, "{:?}", d.presented);
    // ...and the first one is the one up at that moment.
    assert_eq!(d.presented[after], 17_040);
    assert_ascending(&d.presented);
    // The sound does not begin before it either.
    let start = runs(&d.heard)[0].0.unwrap();
    assert!((17_040..=17_050).contains(&start), "sound from {start}");
}

#[test]
fn seeks_past_either_end_stop_there() {
    let d = play_script(
        "start",
        &minute(),
        vec![
            when(
                |d| d.picture() >= 400,
                PlayerEvent::SeekRelative(ms(10_000), SeekDir::Back),
            ),
            when(
                |d| d.flushed.len() == 1 && d.heard.len() > 800,
                PlayerEvent::Quit,
            ),
        ],
    );
    assert!(d.presented[1..].contains(&0), "{:?}", d.presented);
    assert_eq!(runs(&d.heard)[0].0, Some(0));

    let d = play_script(
        "beyond",
        &minute(),
        vec![when(
            |d| d.picture() >= 200,
            PlayerEvent::SeekAbsolute(ms(3_600_000)),
        )],
    );
    // The last picture, not the key frame before it, and that is all.
    assert_eq!(d.picture(), 59_960);
    assert!(d.presented[d.presented.len() - 2] < 2_000);
    assert!(d.heard.is_empty(), "{:?}", runs(&d.heard));
}

#[test]
fn a_held_key_keeps_the_picture_moving_and_adds_up() {
    // Four presses, faster than 2 ms a picture can follow.
    let right = |seen: usize| {
        when(
            move |d| d.picture() >= 200 && d.flushed.len() >= seen,
            PlayerEvent::SeekRelative(ms(7_000), SeekDir::Forward),
        )
    };
    let d = play_script(
        "held",
        &Script {
            picture_cost: 2_000,
            ..minute()
        },
        vec![
            right(0),
            right(0),
            right(1),
            right(2),
            when(|d| d.picture() >= 28_500, PlayerEvent::Quit),
        ],
    );
    let jump = d.presented.windows(2).position(|w| w[1] - w[0] > 5_000);
    let from = d.presented[jump.unwrap()];
    // Every press counts from where the ones before it lead.
    let start = runs(&d.heard)[0].0.unwrap();
    assert!((start - from - 28_000).abs() < 500, "{from} -> {start}");
    // Something was shown between the two, and nothing further back.
    assert_ascending(&d.presented);
    let on_the_way = d
        .presented
        .iter()
        .filter(|&&p| p > from + 5_000 && p < 28_000);
    assert!(on_the_way.count() > 0, "{:?}", d.presented);
}

#[test]
fn a_seek_while_paused_shows_its_picture() {
    let d = play_script(
        "paused",
        &minute(),
        vec![
            when(|d| d.picture() >= 200, PlayerEvent::TogglePause),
            when(|_| true, PlayerEvent::SeekAbsolute(ms(25_000))),
            when(
                |d| d.picture() == 25_000,
                PlayerEvent::SeekAbsolute(ms(5_000)),
            ),
            when(|d| d.picture() == 5_000, PlayerEvent::TogglePause),
            when(|d| d.picture() >= 5_200, PlayerEvent::Quit),
        ],
    );
    assert_eq!(d.presented_paused, [25_000, 5_000]);
    assert_eq!(runs(&d.heard)[0].0, Some(5_000));
}

#[test]
fn a_silent_clip_seeks_to_its_target_too() {
    let d = play_script(
        "silent",
        &Script {
            audio: Vec::new(),
            ..minute()
        },
        vec![
            when(
                |d| d.picture() >= 200,
                PlayerEvent::SeekAbsolute(ms(29_000)),
            ),
            when(|d| d.picture() >= 29_200, PlayerEvent::Quit),
        ],
    );
    let after = d.presented.iter().position(|&p| p > 10_000).unwrap();
    assert_eq!(d.presented[after], 29_000);
    // The next picture shown is a later one of the clip. A stalled
    // machine may skip pictures (a shared CI runner skipped one), so the
    // step is a whole number of pictures, not necessarily one.
    let step = d.presented[after + 1] - d.presented[after];
    assert!(
        step > 0 && step % PICTURE == 0 && step <= 10 * PICTURE,
        "{:?}",
        d.presented
    );
}

/// Each picture came up with the sound of its own time: never before it,
/// and late only as far as a loaded machine makes it.
///
/// A machine that stalls the player's loop makes pictures late by any
/// amount (a shared CI runner showed half of them 55 ms and more behind),
/// but it cannot make one early. A player that is out of sync is off for
/// every picture, so the most punctual one is what is held to the limit.
fn assert_in_sync(d: &Device) {
    let mut late: Vec<_> = d.synced.iter().map(|(pts, sound)| sound - pts).collect();
    late.sort_unstable();
    assert!(late.len() >= 5, "{:?}", d.synced);
    assert!(late[0] >= -10, "early pictures: {:?}", d.synced);
    assert!(late[0] <= 40, "late pictures: {:?}", d.synced);
}

/// The runs of sound and silence played, `(start, length)` in ms, must
/// be `want` to within `slack` ms.
fn assert_heard(d: &Device, want: &[(Option<i64>, i64)], slack: i64) {
    let got = runs(&d.heard);
    let near = |a: i64, b: i64| (a - b).abs() <= slack;
    let same = |a: &(Option<i64>, i64), b: &(Option<i64>, i64)| {
        near(a.0.unwrap_or(-1000), b.0.unwrap_or(-1000)) && near(a.1, b.1)
    };
    assert!(
        got.len() == want.len() && got.iter().zip(want).all(|(a, b)| same(a, b)),
        "heard {got:?}, not {want:?}"
    );
}

#[test]
fn a_late_audio_track_waits_for_its_time() {
    let d = play_script(
        "late",
        &Script {
            video: Some((0, 50)),
            gop: 50,
            audio: vec![(1_000, 2_000)],
            ..Default::default()
        },
        vec![],
    );
    assert_heard(&d, &[(None, 1_000), (Some(1_000), 1_000)], 2);
    assert_in_sync(&d);
}

#[test]
fn an_audio_track_later_than_the_read_ahead_is_in_sync_too() {
    // The picture starts on its own, and the device's clock takes over
    // when the audio shows up.
    let d = play_script(
        "later",
        &Script {
            video: Some((0, 125)),
            gop: 50,
            picture_cost: 5_000,
            audio: vec![(4_000, 5_000)],
            ..Default::default()
        },
        vec![],
    );
    let heard = runs(&d.heard);
    assert_eq!(heard.last(), Some(&(Some(4_000), 1_000)), "{heard:?}");
    assert_in_sync(&d);
    assert_ascending(&d.presented);
}

#[test]
fn a_hole_in_the_audio_is_a_silence() {
    let d = play_script(
        "hole",
        &Script {
            video: Some((0, 50)),
            gop: 50,
            audio: vec![(0, 600), (1_200, 2_000)],
            ..Default::default()
        },
        vec![],
    );
    let want = [(Some(0), 600), (None, 600), (Some(1_200), 800)];
    assert_heard(&d, &want, 2);
    assert_in_sync(&d);
}

#[test]
fn priming_samples_are_not_played() {
    // Two packets before 0 and one that straddles it.
    let d = play_script(
        "priming",
        &Script {
            video: Some((0, 25)),
            gop: 25,
            audio: vec![(-47, 1_000)],
            ..Default::default()
        },
        vec![],
    );
    assert_heard(&d, &[(Some(0), 1_013)], 2);
    assert_in_sync(&d);
}

#[test]
fn a_recording_starts_at_its_first_timestamp() {
    // Not at 0, twenty seconds earlier...
    let d = play_script(
        "broadcast",
        &Script {
            video: Some((20_100, 1_000)),
            gop: 50,
            audio: vec![(20_000, 60_000)],
            ..Default::default()
        },
        vec![
            // ...which is what the user takes it for.
            when(
                |d| d.picture() >= 20_300,
                PlayerEvent::SeekAbsolute(ms(5_100)),
            ),
            when(|d| d.picture() >= 25_300, PlayerEvent::Quit),
        ],
    );
    // From the head of the recording: the very first pictures may be
    // over before a loaded machine gets to show them.
    let first = d.presented[0];
    assert!((20_100..20_600).contains(&first), "{:?}", d.presented);
    assert!(d.presented.contains(&25_100), "{:?}", d.presented);
    assert_eq!(runs(&d.heard)[0].0, Some(25_100));
    assert_in_sync(&d);
}

#[test]
fn a_new_timeline_is_followed_without_a_wait() {
    let d = play_script(
        "splice",
        &Script {
            audio: vec![(0, 500), (30_000, 30_500)],
            ..Default::default()
        },
        vec![],
    );
    assert_heard(&d, &[(Some(0), 500), (Some(30_000), 500)], 2);
}

#[test]
fn pictures_wait_for_the_device_latency() {
    // A Bluetooth headset, say. The queue is not all there is to hear:
    // the player also stays until the end is out.
    let latency = ms(300);
    let d = play_script_late(
        "latency",
        &Script {
            video: Some((0, 50)),
            gop: 50,
            audio: vec![(0, 2_000)],
            ..Default::default()
        },
        vec![],
        latency,
    );
    assert!(d.dry_since.unwrap().elapsed() >= latency);
    assert_in_sync(&d);
}

#[test]
fn a_file_cut_short_is_an_error() {
    let d = play_script_late(
        "cut",
        &Script {
            broken_from: Some(1_000),
            ..minute()
        },
        vec![],
        Duration::ZERO,
    );
    let error = d.error.as_deref().expect("an error");
    assert!(error.contains("could not be read past"), "{error}");
    assert!(error.contains("the file is cut short"), "{error}");
    // Everything up to there has been played.
    assert!(error.contains("00:01.00"), "{error}");
    assert_eq!(d.picture(), 960);
    assert_heard(&d, &[(Some(0), 1_000)], 2);
}

#[test]
fn a_track_nothing_can_be_decoded_of_is_an_error() {
    let script = |garbled_from| Script {
        video: Some((0, 25)),
        gop: 25,
        audio: vec![(0, 1_000)],
        garbled_from,
        ..Default::default()
    };
    let d = play_script_late("garbled", &script(Some(0)), vec![], Duration::ZERO);
    assert_eq!(d.picture(), 960, "the video plays nevertheless");
    let error = d.error.as_deref().expect("an error");
    assert!(error.contains("none of the audio"), "{error}");
    // A few bad packets are not worth more than a word.
    let d = play_script("glitch", &script(Some(900)), vec![]);
    assert_heard(&d, &[(Some(0), 900)], 2);
}

#[test]
fn seeks_go_on_after_the_file_is_read() {
    // Two seconds are read, and decoded, before the first is over.
    let clip = Script {
        video: Some((0, 50)),
        gop: 25,
        video_first: true,
        audio: vec![(0, 2_000)],
        ..Default::default()
    };
    let d = play_script(
        "again",
        &clip,
        vec![
            when(|d| d.picture() >= 1_500, PlayerEvent::SeekAbsolute(ms(400))),
            when(
                |d| d.flushed.len() == 1 && d.picture() >= 1_900,
                PlayerEvent::SeekAbsolute(ms(1_200)),
            ),
        ],
    );
    assert_eq!(d.flushed.len(), 2, "both seeks landed");
    let back = |to| d.presented.windows(2).any(|w| w[0] > w[1] && w[1] == to);
    assert!(back(400) && back(1_200), "{:?}", d.presented);
    assert_eq!(d.picture(), 1_960);
    assert_heard(&d, &[(Some(1_200), 800)], 2);
}

#[test]
fn a_real_clip_seeks_after_it_is_read() {
    // Through the H.264 decoder, flushed at the end and used again.
    let d = play_with(
        job(Some(&clip()), None),
        vec![when(
            |d| d.presented.len() >= 20,
            PlayerEvent::SeekAbsolute(ms(400)),
        )],
        Duration::from_secs(30),
    );
    let steps = d.presented.windows(2).map(|w| w[1] - w[0]);
    let step = steps.filter(|s| *s > 0).min().unwrap();
    let back = d.presented.windows(2).position(|w| w[1] < w[0]).unwrap();
    assert_eq!(d.presented[back + 1], 10 * step, "{:?}", d.presented);
    assert_eq!(d.picture(), 24 * step);
}

/// The fragmented-MP4 ladder `oxideav-hls` vendors: four seconds, five
/// pictures a second, one-second segments, the sound in a rendition of
/// its own.
fn hls_ladder() -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../oxideav-hls/tests/fixtures/fmp4/master.m3u8")
        .to_str()
        .unwrap()
        .to_owned()
}

#[test]
fn an_hls_ladder_plays_to_its_last_picture() {
    let ladder = hls_ladder();
    let d = play(
        job(Some(&ladder), Some(&ladder)),
        None,
        Duration::from_secs(30),
    );
    assert_eq!(d.presented.len(), 20, "{:?}", d.presented);
    assert_ascending(&d.presented);
    let step = d.presented[1] - d.presented[0];
    assert_eq!(d.picture() - d.presented[0], 19 * step);
    // Four seconds of sound, give or take the codec's priming.
    let heard = d.heard.len() as f64 / f64::from(d.rate);
    assert!((3.8..=4.2).contains(&heard), "{heard} s heard");
}

#[test]
fn a_seek_in_an_hls_ladder_goes_to_the_segment_and_resumes_at_the_target() {
    let ladder = hls_ladder();
    // Two pictures in, jump to 2.5 s: inside the third segment.
    let d = play_with(
        job(Some(&ladder), Some(&ladder)),
        vec![when(
            |d| d.presented.len() >= 2,
            PlayerEvent::SeekAbsolute(ms(2_500)),
        )],
        Duration::from_secs(30),
    );
    assert_eq!(d.flushed.len(), 1, "the seek landed");
    let step = d.presented[1] - d.presented[0];
    let jump = d
        .presented
        .windows(2)
        .position(|w| w[1] - w[0] > step)
        .expect("a jump forward");
    let origin = d.presented[0];
    // The picture shown after the jump is the one at the target
    // (those from the start of the segment are decoded, not shown) …
    let resumed = d.presented[jump + 1] - origin;
    assert!(
        (12 * step..=13 * step).contains(&resumed),
        "resumed {resumed} with a step of {step}: {:?}",
        d.presented
    );
    // … and playback goes on to the last one.
    assert_ascending(&d.presented[jump + 1..]);
    assert_eq!(d.picture() - origin, 19 * step);
}
