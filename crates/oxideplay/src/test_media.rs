//! Media whose every timestamp a test decides.
//!
//! A `.script` file is a JSON [`Script`]; the container and the two
//! codecs registered here turn it into packets and frames through the
//! real executor. Time is in milliseconds throughout. A picture is 2×2
//! grey, as light as its number in the track. A sample's value is its own time in the track (plus one from 0
//! on, as 0 is silence), so what the device plays tells when it was meant
//! to be heard. Like real codecs, the video one refuses to start anywhere
//! but on a key frame.
//!
//! Asked for [`SCRIPT_BUFFER`] surfaces, the video decoder hands out
//! each picture as a buffer of its own instead, and a [`Ledger`] keeps
//! count of the buffers that are out.

use std::any::Any;
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oxideav::Registries;
use oxideav_core::packet::PacketFlags;
use oxideav_core::registry::CodecInfo;
use oxideav_core::{
    AudioFrame, CodecCapabilities, CodecId, CodecParameters, CodecResolver, Decoder, Demuxer,
    Error, Frame, Packet, PixelFormat, ReadSeek, Result, SampleFormat, StreamInfo, SurfaceBuffer,
    SurfaceFrame, SurfaceKind, TimeBase, VideoFrame, VideoPlane,
};

pub const RATE: u32 = 8_000;
/// Pictures last 40 ms, audio frames 20 ms.
pub const PICTURE: i64 = 40;
const AUDIO: i64 = 20;

#[derive(Clone, Default)]
pub struct Script {
    /// First timestamp, number of pictures.
    pub video: Option<(i64, i64)>,
    /// Pictures from one key frame to the next.
    pub gop: i64,
    /// Time it takes to decode a picture, in microseconds.
    pub picture_cost: u64,
    /// The video is the file's first stream. (It is the job's second.)
    pub video_first: bool,
    /// The stretches `[from, to)` the audio track covers.
    pub audio: Vec<(i64, i64)>,
    /// The file is unreadable from this timestamp on.
    pub broken_from: Option<i64>,
    /// The decoder refuses the audio from this timestamp on.
    pub garbled_from: Option<i64>,
    /// The ledger of the video decoder's buffers (see [`ledger`]) and
    /// the bytes each one says it pins.
    pub buffers: Option<(u64, usize)>,
}

/// The surface kind of the script video decoder.
pub const SCRIPT_BUFFER: SurfaceKind = SurfaceKind::new("script-buffer");

/// What became of the buffers a script video decoder handed out.
#[derive(Default)]
pub struct Ledger {
    /// Buffers handed out so far.
    pub created: usize,
    /// Timestamps of the ones not given back yet.
    pub live: BTreeSet<i64>,
    /// Most that were out at a time.
    pub peak: usize,
    /// Pictures read back out of a buffer.
    pub read_backs: usize,
}

/// A ledger of its own for a test: its number, for [`Script::buffers`],
/// and the ledger.
pub fn new_ledger() -> (u64, Arc<Mutex<Ledger>>) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    (id, ledger(id))
}

fn ledger(id: u64) -> Arc<Mutex<Ledger>> {
    static LEDGERS: Mutex<Option<HashMap<u64, Arc<Mutex<Ledger>>>>> = Mutex::new(None);
    let mut all = LEDGERS.lock().unwrap();
    all.get_or_insert_default().entry(id).or_default().clone()
}

/// The bytes of the picture at `pts`.
pub fn picture_bytes(pts: i64) -> Vec<u8> {
    vec![pts.div_euclid(PICTURE) as u8; 4]
}

struct Buffer {
    pts: i64,
    pinned: usize,
    ledger: Arc<Mutex<Ledger>>,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.ledger.lock().unwrap().live.remove(&self.pts);
    }
}

impl SurfaceBuffer for Buffer {
    fn kind(&self) -> SurfaceKind {
        SCRIPT_BUFFER
    }
    fn raw_handle(&self) -> *mut std::ffi::c_void {
        std::ptr::null_mut()
    }
    fn read_back(&self) -> Result<VideoFrame> {
        self.ledger.lock().unwrap().read_backs += 1;
        Ok(VideoFrame {
            pts: None,
            planes: vec![VideoPlane {
                stride: 2,
                data: picture_bytes(self.pts),
            }],
        })
    }
    fn pinned_bytes(&self) -> usize {
        self.pinned
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Script {
    /// Write it to a file of its own; returns the path.
    pub fn write(&self, name: &str) -> String {
        let path =
            std::env::temp_dir().join(format!("oxideplay-{}-{name}.script", std::process::id()));
        let json = serde_json::json!([
            self.video,
            self.gop,
            self.picture_cost,
            self.audio,
            self.broken_from,
            self.garbled_from,
            self.video_first,
            self.buffers,
        ]);
        std::fs::write(&path, json.to_string()).expect("write script");
        path.to_str().unwrap().to_owned()
    }

    fn read(input: &mut dyn Read) -> Result<Self> {
        let json: serde_json::Value =
            serde_json::from_reader(input).map_err(|e| Error::invalid(e.to_string()))?;
        let pair = |v: &serde_json::Value| Some((v[0].as_i64()?, v[1].as_i64()?));
        Ok(Self {
            video: pair(&json[0]),
            gop: json[1].as_i64().unwrap_or(1),
            picture_cost: json[2].as_u64().unwrap_or(0),
            audio: (json[3].as_array().into_iter().flatten())
                .filter_map(pair)
                .collect(),
            broken_from: json[4].as_i64(),
            garbled_from: json[5].as_i64(),
            video_first: json[6].as_bool().unwrap_or(false),
            buffers: (|| Some((json[7][0].as_u64()?, json[7][1].as_u64()? as usize)))(),
        })
    }
}

pub fn register(reg: &mut Registries) {
    reg.containers.register_demuxer("script", open);
    reg.containers.register_extension("script", "script");
    reg.codecs.register(
        CodecInfo::new(CodecId::new("script_video"))
            .capabilities(CodecCapabilities::video("script_video").with_decode())
            .decoder(|p| {
                Ok(Box::new(Codec {
                    params: p.clone(),
                    started: false,
                    out: None,
                }))
            }),
    );
    reg.codecs.register(
        CodecInfo::new(CodecId::new("script_audio"))
            .capabilities(CodecCapabilities::audio("script_audio").with_decode())
            .decoder(|p| {
                Ok(Box::new(Codec {
                    params: p.clone(),
                    started: true,
                    out: None,
                }))
            }),
    );
}

struct Track {
    streams: Vec<StreamInfo>,
    packets: Vec<Packet>,
    next: usize,
    broken_from: i64,
}

fn open(mut input: Box<dyn ReadSeek>, _: &dyn CodecResolver) -> Result<Box<dyn Demuxer>> {
    let script = Script::read(&mut input)?;
    let time_base = TimeBase::new(1, 1000);
    let mut streams = Vec::new();
    let mut packets = Vec::new();
    let mut packet = |stream_index: usize, pts: i64, len: i64, keyframe: bool, data: Vec<u8>| {
        packets.push(Packet {
            stream_index: stream_index as u32,
            time_base,
            pts: Some(pts),
            dts: Some(pts),
            duration: Some(len),
            flags: PacketFlags {
                keyframe,
                ..Default::default()
            },
            data,
        });
    };
    let mut stream = |mut params: CodecParameters, end: i64| {
        params.sample_rate = Some(RATE);
        params.channels = Some(1);
        params.sample_format = Some(SampleFormat::S16);
        params.width = Some(2);
        params.height = Some(2);
        params.pixel_format = Some(PixelFormat::Gray8);
        streams.push(StreamInfo {
            index: streams.len() as u32,
            time_base,
            duration: Some(end),
            start_time: None,
            params,
        });
        streams.len() - 1
    };
    for video in [script.video_first, !script.video_first] {
        if let (true, Some((first, count))) = (video, script.video) {
            let id = CodecId::new("script_video");
            let mut params = CodecParameters::video(id);
            if let Some((ledger, pinned)) = script.buffers {
                params.options.insert("ledger", ledger.to_string());
                params.options.insert("pinned", pinned.to_string());
            }
            let index = stream(params, first + count * PICTURE);
            let cost = script.picture_cost.to_le_bytes().to_vec();
            for n in 0..count {
                let key = n % script.gop.max(1) == 0;
                packet(index, first + n * PICTURE, PICTURE, key, cost.clone());
            }
        } else if let (false, Some(&(_, end))) = (video, script.audio.last()) {
            let index = stream(CodecParameters::audio(CodecId::new("script_audio")), end);
            for &(from, to) in &script.audio {
                for pts in (from..to).step_by(AUDIO as usize) {
                    let refused = script.garbled_from.is_some_and(|t| pts >= t);
                    packet(index, pts, AUDIO, true, vec![u8::from(refused)]);
                }
            }
        }
    }
    // A seek lands on a picture; the sound of its time follows it.
    packets.sort_by_key(|p| (p.pts, p.duration != Some(PICTURE)));
    Ok(Box::new(Track {
        streams,
        packets,
        next: 0,
        broken_from: script.broken_from.unwrap_or(i64::MAX),
    }))
}

impl Demuxer for Track {
    fn format_name(&self) -> &str {
        "script"
    }
    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }
    fn next_packet(&mut self) -> Result<Packet> {
        let p = self.packets.get(self.next).ok_or(Error::Eof)?;
        if p.pts >= Some(self.broken_from) {
            return Err(Error::invalid("the file is cut short"));
        }
        self.next += 1;
        Ok(p.clone())
    }
    fn seek_to(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        let points = || {
            (self.packets.iter().enumerate())
                .filter(|(_, p)| p.stream_index == stream_index && p.flags.keyframe)
        };
        let (at, p) = points()
            .take_while(|(_, p)| p.pts <= Some(pts))
            .last()
            .or_else(|| points().next())
            .ok_or_else(|| Error::unsupported("empty track"))?;
        let landed = p.pts.unwrap();
        self.next = at;
        Ok(landed)
    }
}

struct Codec {
    params: CodecParameters,
    /// Has seen a key frame.
    started: bool,
    out: Option<Frame>,
}

impl Decoder for Codec {
    fn codec_id(&self) -> &CodecId {
        &self.params.codec_id
    }
    fn send_packet(&mut self, p: &Packet) -> Result<()> {
        if self.params.width.is_some() && p.data.len() == 8 {
            self.started |= p.flags.keyframe;
            if !self.started {
                return Err(Error::invalid("no reference picture"));
            }
            let cost = u64::from_le_bytes(p.data[..].try_into().unwrap());
            std::thread::sleep(Duration::from_micros(cost));
            let pts = p.pts.unwrap();
            let number = |key| self.params.options.get(key)?.parse::<u64>().ok();
            if self.params.accepts_surface(SCRIPT_BUFFER)
                && let Some(id) = number("ledger")
            {
                let ledger = ledger(id);
                {
                    let mut l = ledger.lock().unwrap();
                    l.created += 1;
                    l.live.insert(pts);
                    l.peak = l.peak.max(l.live.len());
                }
                let buffer = Buffer {
                    pts,
                    pinned: number("pinned").unwrap_or(0) as usize,
                    ledger,
                };
                self.out = Some(Frame::Surface(
                    SurfaceFrame::new(buffer).with_pts(Some(pts)),
                ));
                return Ok(());
            }
            self.out = Some(Frame::Video(VideoFrame {
                pts: p.pts,
                planes: vec![VideoPlane {
                    stride: 2,
                    data: picture_bytes(pts),
                }],
            }));
            return Ok(());
        }
        if p.data[0] != 0 {
            return Err(Error::invalid("garbled"));
        }
        let samples = p.duration.unwrap() * i64::from(RATE) / 1000;
        let first = p.pts.unwrap();
        let data = (0..samples)
            .map(|n| first + (n * 1000).div_euclid(i64::from(RATE)))
            .flat_map(|t| (t as i16).wrapping_add(i16::from(t >= 0)).to_le_bytes())
            .collect();
        self.out = Some(Frame::Audio(AudioFrame {
            samples: samples as u32,
            pts: p.pts,
            data: vec![data],
        }));
        Ok(())
    }
    fn receive_frame(&mut self) -> Result<Frame> {
        self.out.take().ok_or(Error::NeedMore)
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
    fn reset(&mut self) -> Result<()> {
        self.out = None;
        self.started = self.params.width.is_none();
        Ok(())
    }
}

/// What a device was given, split into runs: the time the first sample
/// of each says it belongs to (`None` for silence) and its length in ms.
pub fn runs(samples: &[i16]) -> Vec<(Option<i64>, i64)> {
    let time = |v: i16| (v != 0).then(|| i64::from(v) - i64::from(v > 0));
    let mut runs: Vec<(Option<i64>, i64)> = Vec::new();
    let mut last = None;
    for &v in samples {
        let at = time(v);
        let follows = match (last, at) {
            (Some(Some(a)), Some(b)) => b == a || b == a + 1,
            (Some(None), None) => true,
            _ => false,
        };
        match runs.last_mut() {
            Some((_, len)) if follows => *len += 1,
            _ => runs.push((at, 1)),
        }
        last = Some(at);
    }
    for (_, len) in &mut runs {
        *len = *len * 1000 / i64::from(RATE);
    }
    runs
}
