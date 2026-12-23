//! Real-time playback through the real executor, [`ChannelSink`] and
//! [`PlayerEngine`], against a driver whose audio device is simulated:
//! it "plays" queued samples at their own rate and its clock stops when
//! it runs dry, like the hardware ones. Pins that every stream plays to
//! its end, whatever the other one does, and that a seek leaves no
//! trace of the old position.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxideav::Registries;
use oxideav::pipeline::{CodecPreferences, Executor, Job};
use oxideav_core::{AudioFrame, CodecParameters, Result, VideoFrame};

use crate::driver::{OutputDriver, PlayerEvent};
use crate::engine::{EngineMsg, PlayerEngine};
use crate::job_sink::ChannelSink;
use crate::media_controls::{NoopMediaControls, TrackInfo};

/// Simulated device: `queued` samples, drained by the wall clock.
struct Device {
    rate: u32,
    played: f64,
    queued: f64,
    last: Instant,
    /// Samples the device wants before it starts, like the 1 s preroll
    /// of the system audio engine.
    preroll: Option<f64>,
    presented: Vec<i64>,
    /// Samples dropped by each flush.
    flushed: Vec<f64>,
    /// Seek to issue once this many samples are queued: (depth, target).
    seek: Option<(f64, Duration)>,
}

impl Device {
    fn tick(&mut self) {
        let dt = self.last.elapsed().as_secs_f64();
        self.last = Instant::now();
        if self.preroll.is_none() {
            let n = (dt * f64::from(self.rate)).min(self.queued);
            self.queued -= n;
            self.played += n;
        }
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
        d.presented.push(frame.pts.unwrap_or(-1));
        Ok(())
    }
    fn queue_audio(&mut self, frame: &AudioFrame) -> Result<()> {
        let mut d = self.device.lock().unwrap();
        d.tick();
        d.queued += f64::from(frame.samples);
        if d.preroll.is_some_and(|p| d.queued >= p) {
            d.preroll = None;
        }
        Ok(())
    }
    fn poll_events(&mut self) -> Vec<PlayerEvent> {
        let mut d = self.device.lock().unwrap();
        match d.seek {
            Some((depth, target)) if d.queued >= depth => {
                d.seek = None;
                vec![PlayerEvent::SeekAbsolute(target)]
            }
            _ => Vec::new(),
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
    fn set_paused(&mut self, _paused: bool) {}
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
/// player is still going after `limit`.
fn play(job: serde_json::Value, seek: Option<(f64, Duration)>, limit: Duration) -> Device {
    let has_audio = job["@display"].get("audio").is_some();
    let device = Arc::new(Mutex::new(Device {
        rate: 48_000,
        played: 0.0,
        queued: 0.0,
        last: Instant::now(),
        preroll: Some(48_000.0),
        presented: Vec::new(),
        flushed: Vec::new(),
        seek,
    }));
    let log = device.clone();
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reg = Registries::new();
        oxideav_meta::register_all(&mut reg);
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
            #[cfg(not(target_os = "fullrust"))]
            None,
            Box::new(NoopMediaControls),
            TrackInfo::default(),
        )
        .run();
        let _ = done_tx.send(result.is_ok());
    });
    assert_eq!(
        done_rx.recv_timeout(limit),
        Ok(true),
        "the player did not finish: {:?} pictures up",
        log.lock().unwrap().presented.len()
    );
    Arc::try_unwrap(log)
        .unwrap_or_else(|_| panic!("driver still alive"))
        .into_inner()
        .unwrap()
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
