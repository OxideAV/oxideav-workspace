//! Which decoder plays a stream: a hardware bridge or the pure-Rust
//! one (`--hwaccel[=MODE]`, `--no-hwaccel`).
//!
//! The executor picks decoders with `oxideav::pipeline`'s
//! `CodecPreferences`: every implementation registered for the codec
//! is a candidate, tried in priority order, and a hardware candidate
//! that fails before its first picture hands the packets it was given
//! to the next one. This module only decides the order.
//!
//! On macOS the default order ([`HwAccel::Auto`]) starts with the video
//! chip for the codecs in [`CHIP_CODECS`]. For each of them a second
//! implementation is registered next to the VideoToolbox bridge: the
//! same factory, asked for a session that *requires* hardware
//! (`options["hardware"] = "require"`). VideoToolbox then either
//! decodes on the chip or refuses the stream, and the pure-Rust decoder
//! takes over from the first packet; it never falls back to the
//! system's own software decoders, whose pictures are not always exact
//! (interlaced H.264) and cost as much processor time as ours.

use std::sync::Mutex;

use oxideav::pipeline::CodecPreferences;
use oxideav_core::registry::CodecInfo;
use oxideav_core::{CodecId, CodecParameters, CodecRegistry, Decoder, DecoderFactory, Result};

/// The value of `--hwaccel`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum HwAccel {
    /// macOS: the video chip first for H.264, HEVC, VP9, ProRes and
    /// AV1, the pure-Rust decoders first for every other codec. Other
    /// systems: the same as `software-first`.
    #[default]
    Auto,
    /// Hardware decoders first for every codec they register, whatever
    /// they decode with; pure-Rust decoders as the fallback.
    #[value(alias = "hardware-first")]
    On,
    /// Pure-Rust decoders only.
    #[value(alias = "software-only")]
    Off,
    /// Pure-Rust decoders first; a hardware decoder only for a stream
    /// no pure-Rust decoder takes.
    SoftwareFirst,
}

impl HwAccel {
    /// The mode the two flags ask for: `--no-hwaccel` is `off`, a bare
    /// `--hwaccel` arrives here as `on`, neither is `auto`.
    pub(crate) fn from_flags(hwaccel: Option<HwAccel>, no_hwaccel: bool) -> Self {
        if no_hwaccel {
            HwAccel::Off
        } else {
            hwaccel.unwrap_or_default()
        }
    }
}

/// Codecs the video chip goes first for under [`HwAccel::Auto`]: the
/// ones Apple's chips decode. `h265` and `hevc` are two ids of one
/// codec. For H.264, HEVC, VP9 and AV1 the chip's pictures are the
/// pure-Rust decoders', byte for byte; a 10-bit ProRes stream comes
/// out of the chip at 10 bits (see the README). MPEG-2, MPEG-4 part 2,
/// MJPEG and VVC stay with the pure-Rust decoders.
pub(crate) const CHIP_CODECS: [&str; 6] = ["h264", "h265", "hevc", "vp9", "prores", "av1"];

/// What the names of the VideoToolbox bridge's implementations end in.
const BRIDGE_SUFFIX: &str = "_videotoolbox";

/// What is added to a bridge implementation's name for its
/// chip-or-nothing twin.
const CHIP_SUFFIX: &str = "_chip";

/// Registered priorities are ~10 (hardware) and ~100 (software); the
/// boost of the preferred implementations only has to exceed that span.
const BOOST: i32 = 1_000_000;

/// A decoder factory is a plain function, so the chip-or-nothing ones
/// cannot hold the bridge factory they call: each reads its own entry
/// here. One entry per distinct bridge factory, never removed.
const SLOTS: usize = 8;
static BRIDGES: Mutex<Vec<DecoderFactory>> = Mutex::new(Vec::new());

/// The slot holding `bridge`, taken on first use. `None` when every
/// slot is in use by another factory.
fn slot_for(bridge: DecoderFactory) -> Option<usize> {
    let mut slots = BRIDGES.lock().unwrap_or_else(|e| e.into_inner());
    let found = slots.iter().position(|f| *f as usize == bridge as usize);
    found.or_else(|| {
        (slots.len() < SLOTS).then(|| {
            slots.push(bridge);
            slots.len() - 1
        })
    })
}

/// The bridge factory of slot `N` with `options["hardware"]` set to
/// `require`, unless the stream's parameters already say what they want.
fn chip_decoder<const N: usize>(params: &CodecParameters) -> Result<Box<dyn Decoder>> {
    let bridge = BRIDGES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(N)
        .copied()
        .ok_or_else(|| oxideav_core::Error::unsupported("no hardware bridge in this slot"))?;
    if params.options.get("hardware").is_some() {
        return bridge(params);
    }
    let mut params = params.clone();
    params.options.insert("hardware", "require");
    bridge(&params)
}

const CHIP_FACTORIES: [DecoderFactory; SLOTS] = [
    chip_decoder::<0>,
    chip_decoder::<1>,
    chip_decoder::<2>,
    chip_decoder::<3>,
    chip_decoder::<4>,
    chip_decoder::<5>,
    chip_decoder::<6>,
    chip_decoder::<7>,
];

/// Register a chip-or-nothing twin of the VideoToolbox decoder of every
/// codec in [`CHIP_CODECS`] that has one. Returns the twins' names.
fn install_chip_decoders(codecs: &mut CodecRegistry) -> Vec<String> {
    let mut names = Vec::new();
    for id in CHIP_CODECS {
        let id = CodecId::new(id);
        let bridge = codecs.implementations(&id).iter().find_map(|i| {
            let caps = &i.caps;
            (caps.hardware_accelerated && caps.implementation.ends_with(BRIDGE_SUFFIX))
                .then_some((caps.clone(), i.make_decoder?))
        });
        let Some((mut caps, factory)) = bridge else {
            continue;
        };
        let Some(slot) = slot_for(factory) else {
            continue;
        };
        caps.implementation.push_str(CHIP_SUFFIX);
        caps.encode = false;
        if !names.contains(&caps.implementation) {
            names.push(caps.implementation.clone());
        }
        codecs.register(
            CodecInfo::new(id)
                .capabilities(caps)
                .decoder(CHIP_FACTORIES[slot]),
        );
    }
    names
}

/// The names of every pure-Rust decoder.
fn software_decoders(codecs: &CodecRegistry) -> Vec<String> {
    let mut sw: Vec<String> = codecs
        .all_implementations()
        .filter(|(_, i)| !i.caps.hardware_accelerated && i.make_decoder.is_some())
        .map(|(_, i)| i.caps.implementation.clone())
        .collect();
    sw.sort();
    sw.dedup();
    sw
}

/// Decoder-selection policy for playback under `mode`, on this system.
/// [`HwAccel::Auto`] on macOS adds implementations to `codecs` (see the
/// module docs); nothing else changes the registry.
pub(crate) fn codec_preferences(codecs: &mut CodecRegistry, mode: HwAccel) -> CodecPreferences {
    preferences(codecs, mode, cfg!(target_os = "macos"))
}

/// [`codec_preferences`], with `chip_first` saying whether
/// [`HwAccel::Auto`] puts the video chip first for [`CHIP_CODECS`].
///
/// Pure-Rust decoders are put first by a priority boost that out-ranks
/// any hardware bridge, so a bridge is only reached for a codec the
/// library does not implement, or when the pure-Rust decoder refuses
/// the stream. The chip-or-nothing decoders get the same boost, which
/// leaves them ahead of the pure-Rust ones by their registered
/// priority; the plain bridge stays last.
fn preferences(codecs: &mut CodecRegistry, mode: HwAccel, chip_first: bool) -> CodecPreferences {
    match mode {
        HwAccel::On => CodecPreferences::default(),
        HwAccel::Off => CodecPreferences::default().with_no_hardware(true),
        HwAccel::SoftwareFirst | HwAccel::Auto => {
            let mut prefer = software_decoders(codecs);
            if mode == HwAccel::Auto && chip_first {
                prefer.extend(install_chip_decoders(codecs));
            }
            CodecPreferences::default()
                .with_prefer(prefer)
                .with_boost(BOOST)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use oxideav::pipeline::make_decoder_with;
    use oxideav_core::{CodecCapabilities, Error, Frame, Packet, TimeBase, VideoFrame, VideoPlane};

    use super::*;

    thread_local! {
        /// The decoders the stub factories built on this thread, in
        /// order: the implementation and its `hardware` option.
        static BUILT: RefCell<Vec<(&'static str, Option<String>)>> =
            const { RefCell::new(Vec::new()) };
    }

    fn built() -> Vec<(&'static str, Option<String>)> {
        BUILT.with(|b| b.borrow().clone())
    }

    /// Emits one picture per packet, or refuses every packet.
    struct Stub {
        id: CodecId,
        refuses: bool,
        out: Option<Frame>,
    }

    impl Decoder for Stub {
        fn codec_id(&self) -> &CodecId {
            &self.id
        }
        fn send_packet(&mut self, p: &Packet) -> Result<()> {
            if self.refuses {
                return Err(Error::unsupported("this chip does not take the stream"));
            }
            self.out = Some(Frame::Video(VideoFrame {
                pts: p.pts,
                planes: vec![VideoPlane {
                    stride: 1,
                    data: p.data.clone(),
                }],
            }));
            Ok(())
        }
        fn receive_frame(&mut self) -> Result<Frame> {
            self.out.take().ok_or(Error::NeedMore)
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn stub(name: &'static str, p: &CodecParameters, refuses: bool) -> Result<Box<dyn Decoder>> {
        let hardware = p.options.get("hardware").map(str::to_owned);
        BUILT.with(|b| b.borrow_mut().push((name, hardware)));
        Ok(Box::new(Stub {
            id: p.codec_id.clone(),
            refuses,
            out: None,
        }))
    }

    /// A bridge that, like VideoToolbox, opens its session on the first
    /// packet. Asked to require hardware it has none to offer; left to
    /// itself it decodes (with the system's software).
    fn bridge(p: &CodecParameters) -> Result<Box<dyn Decoder>> {
        stub("bridge", p, p.options.get("hardware") == Some("require"))
    }

    fn software(p: &CodecParameters) -> Result<Box<dyn Decoder>> {
        stub("software", p, false)
    }

    /// A pure-Rust decoder and a VideoToolbox-named bridge for `id`.
    fn registry(id: &str) -> CodecRegistry {
        let mut reg = CodecRegistry::new();
        let hw = format!("{id}{BRIDGE_SUFFIX}");
        reg.register(
            CodecInfo::new(CodecId::new(id))
                .capabilities(
                    CodecCapabilities::video(hw)
                        .with_decode()
                        .with_hardware(true)
                        .with_priority(10),
                )
                .decoder(bridge),
        );
        reg.register(
            CodecInfo::new(CodecId::new(id))
                .capabilities(
                    CodecCapabilities::video(id)
                        .with_decode()
                        .with_priority(100),
                )
                .decoder(software),
        );
        reg
    }

    fn packet(n: u8) -> Packet {
        Packet {
            stream_index: 0,
            time_base: TimeBase::MILLIS,
            pts: Some(i64::from(n) * 40),
            dts: Some(i64::from(n) * 40),
            duration: Some(40),
            flags: Default::default(),
            data: vec![n],
        }
    }

    /// Decode three packets of `id` under `mode`; the pictures' first
    /// bytes, which are the packets' numbers.
    fn decode(id: &str, mode: HwAccel, chip_first: bool) -> Vec<u8> {
        BUILT.with(|b| b.borrow_mut().clear());
        let mut reg = registry(id);
        let prefs = preferences(&mut reg, mode, chip_first);
        let params = CodecParameters::video(CodecId::new(id));
        let mut d = make_decoder_with(&reg, &params, &prefs).expect("decoder");
        let mut seen = Vec::new();
        for n in 0..3 {
            d.send_packet(&packet(n)).expect("send");
            while let Ok(Frame::Video(f)) = d.receive_frame() {
                assert_eq!(f.pts, Some(i64::from(n) * 40));
                seen.push(f.planes[0].data[0]);
            }
        }
        seen
    }

    #[test]
    fn the_flags_name_a_mode() {
        use clap::Parser;
        let mode = |args: &[&str]| {
            let argv = [&["oxideplay"], args, &["x.mp4"]].concat();
            let cli = crate::Cli::try_parse_from(argv).map_err(|e| e.kind())?;
            assert_eq!(cli.input.as_deref(), Some("x.mp4"));
            Ok::<_, clap::error::ErrorKind>(HwAccel::from_flags(cli.hwaccel, cli.no_hwaccel))
        };
        assert_eq!(mode(&[]), Ok(HwAccel::Auto));
        // The two flags as they were: a bare `--hwaccel` takes no
        // value, so the path after it is still the input.
        assert_eq!(mode(&["--hwaccel"]), Ok(HwAccel::On));
        assert_eq!(mode(&["--no-hwaccel"]), Ok(HwAccel::Off));
        assert_eq!(mode(&["--hwaccel=auto"]), Ok(HwAccel::Auto));
        assert_eq!(mode(&["--hwaccel=on"]), Ok(HwAccel::On));
        assert_eq!(mode(&["--hwaccel=hardware-first"]), Ok(HwAccel::On));
        assert_eq!(mode(&["--hwaccel=off"]), Ok(HwAccel::Off));
        assert_eq!(mode(&["--hwaccel=software-only"]), Ok(HwAccel::Off));
        assert_eq!(
            mode(&["--hwaccel=software-first"]),
            Ok(HwAccel::SoftwareFirst)
        );
        assert!(mode(&["--hwaccel=sometimes"]).is_err());
        assert!(mode(&["--hwaccel", "--no-hwaccel"]).is_err());
    }

    #[test]
    fn the_chip_goes_first_and_hands_over_from_the_first_packet() {
        // The chip-or-nothing twin is built first and asked to require
        // hardware. It refuses on the first packet; the pure-Rust
        // decoder then gets every packet, the first one included. The
        // plain bridge is never built.
        for id in CHIP_CODECS {
            assert_eq!(decode(id, HwAccel::Auto, true), [0, 1, 2]);
            assert_eq!(
                built(),
                [("bridge", Some("require".into())), ("software", None)],
                "{id}"
            );
        }
    }

    #[test]
    fn other_codecs_and_other_systems_start_with_the_rust_decoder() {
        // Not chip codecs.
        for id in ["mpeg2video", "mpeg4video", "h266", "mjpeg"] {
            assert_eq!(decode(id, HwAccel::Auto, true), [0, 1, 2]);
            assert_eq!(built(), [("software", None)], "{id}");
        }
        // A chip codec where `auto` is not chip-first, and the mode
        // that asks for this order by name.
        assert_eq!(decode("h264", HwAccel::Auto, false), [0, 1, 2]);
        assert_eq!(built(), [("software", None)]);
        assert_eq!(decode("h264", HwAccel::SoftwareFirst, true), [0, 1, 2]);
        assert_eq!(built(), [("software", None)]);
    }

    #[test]
    fn on_and_off_keep_their_meaning() {
        // `on`: the bridge as registered, free to decode as it likes.
        assert_eq!(decode("h264", HwAccel::On, true), [0, 1, 2]);
        assert_eq!(built(), [("bridge", None)]);
        assert_eq!(decode("mpeg2video", HwAccel::On, true), [0, 1, 2]);
        assert_eq!(built(), [("bridge", None)]);
        // `off`: no hardware implementation is even built.
        assert_eq!(decode("h264", HwAccel::Off, true), [0, 1, 2]);
        assert_eq!(built(), [("software", None)]);
        let mut reg = registry("h264");
        assert!(preferences(&mut reg, HwAccel::Off, true).no_hardware);
        assert_eq!(reg.implementations(&CodecId::new("h264")).len(), 2);
    }

    #[test]
    fn a_chip_codec_without_a_rust_decoder_still_plays() {
        // Chip-or-nothing refuses, no pure-Rust decoder: the plain
        // bridge is the last candidate and takes the stream.
        BUILT.with(|b| b.borrow_mut().clear());
        let mut reg = CodecRegistry::new();
        reg.register(
            CodecInfo::new(CodecId::new("av1"))
                .capabilities(
                    CodecCapabilities::video(format!("av1{BRIDGE_SUFFIX}"))
                        .with_decode()
                        .with_hardware(true)
                        .with_priority(10),
                )
                .decoder(bridge),
        );
        let prefs = preferences(&mut reg, HwAccel::Auto, true);
        let params = CodecParameters::video(CodecId::new("av1"));
        let mut d = make_decoder_with(&reg, &params, &prefs).expect("decoder");
        d.send_packet(&packet(7)).expect("send");
        let Ok(Frame::Video(f)) = d.receive_frame() else {
            panic!("no picture");
        };
        assert_eq!(f.planes[0].data, [7]);
        assert_eq!(
            built(),
            [("bridge", Some("require".into())), ("bridge", None)]
        );
    }

    /// The pictures of the H.264 fixture under `mode`, through the
    /// registry the player uses.
    fn fixture_pictures(mode: HwAccel) -> Vec<(Option<i64>, Vec<Vec<u8>>)> {
        use oxideav_core::ReadSeek;
        let mut reg = oxideav::Registries::new();
        oxideav_meta::register_all(&mut reg);
        let prefs = codec_preferences(&mut reg.codecs, mode);
        let clip = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../oxideav-cli/tests/fixtures/h264_testsrc_128x96_25f.mp4"
        );
        let mut file: Box<dyn ReadSeek> = Box::new(std::fs::File::open(clip).expect("fixture"));
        let format = reg
            .containers
            .probe_input(&mut *file, Some("mp4"))
            .expect("probe");
        let mut demuxer = reg
            .containers
            .open_demuxer(&format, file, &reg.codecs)
            .expect("demuxer");
        let stream = demuxer.streams()[0].clone();
        let mut d = make_decoder_with(&reg.codecs, &stream.params, &prefs).expect("decoder");
        let mut pictures = Vec::new();
        let mut drain = |d: &mut dyn Decoder| {
            while let Ok(f) = d.receive_frame() {
                if let Frame::Video(f) = f {
                    // Rows without their padding: decoders are free
                    // to choose their stride.
                    let planes = f
                        .planes
                        .iter()
                        .enumerate()
                        .map(|(n, p)| {
                            let width = if n == 0 { 128 } else { 64 };
                            p.data
                                .chunks(p.stride)
                                .flat_map(|row| row[..width].to_vec())
                                .collect()
                        })
                        .collect();
                    pictures.push((f.pts, planes));
                }
            }
        };
        loop {
            match demuxer.next_packet() {
                Ok(p) if p.stream_index == stream.index => {
                    d.send_packet(&p).expect("send");
                    drain(&mut *d);
                }
                Ok(_) => {}
                Err(Error::Eof) => break,
                Err(e) => panic!("{e}"),
            }
        }
        d.flush().expect("flush");
        drain(&mut *d);
        pictures.sort_by_key(|(pts, _)| *pts);
        pictures
    }

    /// Whatever this machine has — a video chip, a VideoToolbox without
    /// one, no bridge at all — the default order gives the pictures of
    /// the pure-Rust decoder, all of them.
    #[test]
    fn the_default_order_gives_the_rust_decoders_pictures() {
        let rust = fixture_pictures(HwAccel::Off);
        assert_eq!(rust.len(), 25);
        let auto = fixture_pictures(HwAccel::Auto);
        assert_eq!(auto.len(), 25);
        assert!(auto == rust, "pictures differ between the two orders");
    }
}
