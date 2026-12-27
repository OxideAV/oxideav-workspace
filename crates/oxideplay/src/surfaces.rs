//! Pictures that stay in the decoder's buffer (`--surfaces`).
//!
//! A hardware decoder writes its pictures into buffers the graphics
//! processor can read as they are. A sink that says so
//! ([`JobSink::accepted_surfaces`](oxideav::pipeline::JobSink::accepted_surfaces))
//! is handed such a buffer as a
//! [`Frame::Surface`](oxideav_core::Frame::Surface) instead of a copy of
//! its bytes, and the video output draws from it.
//!
//! The sink has to answer before the first decoder is built, which is
//! before the window exists, so the request goes by what the command
//! line selects ([`requested`]): the kinds the chosen video output can
//! be expected to draw. What the output really draws is known once it
//! is up ([`OutputDriver::accepted_surfaces`](crate::driver::OutputDriver::accepted_surfaces));
//! a surface it does not take is read back into memory by the engine,
//! never dropped.
//!
//! A surface that is held keeps one of the decoder's buffers from being
//! reused. Three places hold them, each bounded:
//!
//! * the executor's own queues, by its `ChannelCaps::surfaces`;
//! * the channel from the sink to the engine, by the [`Gate`] of this
//!   module — the channel is sized for audio frames and would otherwise
//!   take dozens of pictures;
//! * the engine's presentation queue, by the same memory budget as
//!   pictures in memory, counted with
//!   [`SurfaceFrame::pinned_bytes`](oxideav_core::SurfaceFrame::pinned_bytes).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use oxideav_core::{SurfaceFrame, SurfaceKind, VideoFrame};

/// The value of `--surfaces`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Surfaces {
    /// Leave a hardware decoder's pictures in its buffers wherever the
    /// video output can draw them from there (macOS: VideoToolbox
    /// pictures in a winit window). Everything else gets pictures in
    /// memory, as with `off`.
    #[default]
    Auto,
    /// Every picture is copied into memory by its decoder.
    Off,
}

/// The surface kind of the VideoToolbox decoders, asked for by name.
#[cfg_attr(not(all(oxideplay_winit, target_os = "macos")), allow(dead_code))]
pub(crate) const CV_PIXEL_BUFFER: SurfaceKind = SurfaceKind::new("cv-pixel-buffer");

/// The surface kinds the sink asks the decoders for when the video
/// output is `--vo <vo>`.
///
/// Only an output that draws on the GPU is worth asking for: `hash`,
/// `ansi`, `sdl2` and `null` need the bytes of every picture, so their
/// decoders copy each one out once, on the decoding thread, as they
/// always did.
pub(crate) fn requested(mode: Surfaces, vo: &str) -> Vec<SurfaceKind> {
    let gpu_output = matches!(vo, "auto" | "winit");
    if mode == Surfaces::Off || !gpu_output {
        return Vec::new();
    }
    #[cfg(all(oxideplay_winit, target_os = "macos"))]
    return vec![CV_PIXEL_BUFFER];
    #[cfg(not(all(oxideplay_winit, target_os = "macos")))]
    Vec::new()
}

/// One line for the startup banner: what was asked of the decoders and
/// what the video output takes. (Printed where `auto` would ask.)
pub(crate) fn describe(mode: Surfaces, asked: &[SurfaceKind], taken: &[SurfaceKind]) -> String {
    let names = |kinds: &[SurfaceKind]| {
        let names: Vec<_> = kinds.iter().map(SurfaceKind::as_str).collect();
        names.join(", ")
    };
    match (mode, asked.is_empty()) {
        (Surfaces::Off, _) => {
            "off (--surfaces=off): decoders copy every picture into memory".into()
        }
        (Surfaces::Auto, true) => "none: this video output takes pictures in memory".into(),
        (Surfaces::Auto, false) if asked.iter().all(|k| taken.contains(k)) => format!(
            "{}: a hardware decoder's pictures are drawn from its own buffers",
            names(asked)
        ),
        (Surfaces::Auto, false) => format!(
            "{} asked for, but the video output cannot draw from it: read back into memory",
            names(asked)
        ),
    }
}

/// A decoded picture on its way to the screen.
pub(crate) enum Picture {
    /// Its bytes.
    Memory(VideoFrame),
    /// The decoder's buffer.
    Surface(SurfaceFrame),
}

impl Picture {
    pub(crate) fn pts(&self) -> Option<i64> {
        match self {
            Self::Memory(f) => f.pts,
            Self::Surface(s) => s.pts,
        }
    }

    /// What holding this picture costs: the bytes of its planes, or the
    /// decoder memory a surface keeps from being reused. `fallback` is
    /// asked for a surface whose creator cannot tell.
    pub(crate) fn bytes(&self, fallback: impl FnOnce() -> usize) -> usize {
        match self {
            Self::Memory(f) => f.planes.iter().map(|p| p.data.len()).sum(),
            Self::Surface(s) => match s.pinned_bytes() {
                0 => fallback(),
                n => n,
            },
        }
    }
}

/// How the pictures of the video stream get to the screen, for the one
/// line that says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VideoPath {
    /// The decoder returns pictures in memory.
    Memory,
    /// Surfaces, drawn from the decoder's buffers.
    InPlace(SurfaceKind),
    /// Surfaces, read back into memory before they are shown.
    ReadBack(SurfaceKind),
}

impl std::fmt::Display for VideoPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Memory => f.write_str("memory (the decoder returns pictures in memory)"),
            Self::InPlace(kind) => write!(
                f,
                "surface ({kind}): drawn from the decoder's buffers, no copy"
            ),
            Self::ReadBack(kind) => write!(
                f,
                "surface ({kind}) read back into memory: the video output does not draw it in place"
            ),
        }
    }
}

/// Surfaces the channel from the sink to the engine may hold at a time.
/// As in the executor's own queues: a few pictures keep both sides from
/// waiting on each other, and each one costs a decoder buffer.
pub(crate) const CHANNEL_SURFACES: usize = 4;

/// Bound on the surfaces in the channel between the sink (which
/// [`admit`](Self::admit)s one before it sends it) and the engine
/// (which [`release`](Self::release)s it on receipt).
pub(crate) struct Gate {
    held: Mutex<usize>,
    freed: Condvar,
    max: usize,
    /// The engine is gone: nothing will be released any more.
    closed: AtomicBool,
}

impl Gate {
    pub(crate) fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            held: Mutex::new(0),
            freed: Condvar::new(),
            max: max.max(1),
            closed: AtomicBool::new(false),
        })
    }

    /// Take a slot, waiting while the channel is at its bound. `false`
    /// when the receiving side has closed the gate.
    pub(crate) fn admit(&self) -> bool {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        while *held >= self.max {
            if self.closed.load(Ordering::Acquire) {
                return false;
            }
            // The timeout only bounds how late a close is noticed.
            held = self
                .freed
                .wait_timeout(held, Duration::from_millis(20))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *held += 1;
        true
    }

    /// Give a slot back.
    pub(crate) fn release(&self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        *held = held.saturating_sub(1);
        self.freed.notify_one();
    }

    /// Surfaces in the channel right now.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        *self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop holding the sink back: the engine takes nothing more.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.freed.notify_all();
    }
}

/// The engine's end of a [`Gate`]: closes it when the engine goes.
pub(crate) struct GateKeeper(pub(crate) Arc<Gate>);

impl Drop for GateKeeper {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_gpu_output_on_macos_asks_for_surfaces() {
        let on_macos = cfg!(all(oxideplay_winit, target_os = "macos"));
        for vo in ["auto", "winit"] {
            let asked = requested(Surfaces::Auto, vo);
            assert_eq!(asked == [CV_PIXEL_BUFFER], on_macos, "{vo}");
            assert_eq!(asked.is_empty(), !on_macos, "{vo}");
            assert!(requested(Surfaces::Off, vo).is_empty(), "{vo}");
        }
        // Outputs that need the bytes of every picture never ask.
        for vo in ["hash", "ansi", "sdl2", "null", "none", "no-such-driver"] {
            assert!(requested(Surfaces::Auto, vo).is_empty(), "{vo}");
            assert!(requested(Surfaces::Off, vo).is_empty(), "{vo}");
        }
    }

    #[test]
    fn the_flag_names_a_mode() {
        use clap::Parser;
        let mode = |args: &[&str]| {
            let argv = [&["oxideplay"], args, &["x.mp4"]].concat();
            crate::Cli::try_parse_from(argv)
                .map(|cli| cli.surfaces)
                .map_err(|e| e.kind())
        };
        assert_eq!(mode(&[]), Ok(Surfaces::Auto));
        assert_eq!(mode(&["--surfaces=auto"]), Ok(Surfaces::Auto));
        assert_eq!(mode(&["--surfaces=off"]), Ok(Surfaces::Off));
        assert_eq!(mode(&["--surfaces", "off"]), Ok(Surfaces::Off));
        assert!(mode(&["--surfaces=on"]).is_err());
    }

    #[test]
    fn the_banner_says_what_was_asked_and_what_is_taken() {
        let kind = [CV_PIXEL_BUFFER];
        assert!(describe(Surfaces::Off, &[], &[]).starts_with("off"));
        assert!(describe(Surfaces::Auto, &[], &[]).starts_with("none"));
        let drawn = describe(Surfaces::Auto, &kind, &kind);
        assert!(drawn.starts_with("cv-pixel-buffer: "), "{drawn}");
        let copied = describe(Surfaces::Auto, &kind, &[]);
        assert!(copied.contains("read back"), "{copied}");
    }

    #[test]
    fn the_gate_admits_up_to_its_bound_and_lets_go_when_closed() {
        let gate = Gate::new(2);
        assert!(gate.admit());
        assert!(gate.admit());
        assert_eq!(gate.held(), 2);
        // A third waits until a slot is given back …
        let waiting = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.admit())
        };
        gate.release();
        assert!(waiting.join().unwrap());
        assert_eq!(gate.held(), 2);
        // … or until the engine is gone.
        let waiting = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.admit())
        };
        drop(GateKeeper(gate.clone()));
        assert!(!waiting.join().unwrap());
        // Releasing more than was taken does not wrap.
        for _ in 0..4 {
            gate.release();
        }
        assert_eq!(gate.held(), 0);
    }
}
