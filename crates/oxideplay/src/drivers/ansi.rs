//! True-colour video drawn with half-block characters on stdout.
//!
//! Needs only a terminal that understands 24-bit ANSI colour, so it works
//! over SSH and on machines without a window system. The picture is sized
//! from `COLUMNS` and `LINES`.

use std::io::{self, Write};

use oxideav_core::{CodecParameters, Error, PixelFormat, Result, VideoFrame};
use oxideav_pixfmt::{ConvertOptions, FrameInfo, convert};

use super::engine::VideoEngine;

pub struct Terminal(pub FrameInfo);

impl VideoEngine for Terminal {
    fn info(&self) -> String {
        "ANSI true-color terminal".into()
    }

    fn set_source_video_params(&mut self, p: &CodecParameters) {
        self.0.format = p.pixel_format.unwrap_or(self.0.format);
        self.0.width = p.width.unwrap_or(self.0.width);
        self.0.height = p.height.unwrap_or(self.0.height);
    }

    fn present(&mut self, frame: &VideoFrame) -> Result<()> {
        let (w, h) = (self.0.width as usize, self.0.height as usize);
        if w == 0 || h == 0 {
            return Err(Error::invalid("empty video frame"));
        }
        let rgb = convert(
            frame,
            self.0,
            PixelFormat::Rgb24,
            &ConvertOptions::default(),
        )?;
        let plane = rgb
            .planes
            .first()
            .ok_or_else(|| Error::invalid("missing RGB plane"))?;
        // Each half-block represents two vertically adjacent square pixels.
        let dimension = |key, default| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(default)
                .clamp(3, 512)
                - 1
        };
        let lines = dimension("LINES", 24);
        let cols = dimension("COLUMNS", 80).min(lines * 2 * w / h).max(1);
        let rows = (cols * h / w).max(1).div_ceil(2).min(lines);
        let mut buf = Vec::new();
        write!(buf, "\x1b[H")?;
        for y in 0..rows {
            for x in 0..cols {
                for (code, line) in [(38, y * 2), (48, y * 2 + 1)] {
                    let start = (line * h / (2 * rows))
                        .checked_mul(plane.stride)
                        .and_then(|p| p.checked_add((x * w / cols) * 3))
                        .ok_or_else(|| Error::invalid("invalid RGB stride"))?;
                    let [r, g, b, ..] = plane.data.get(start..).unwrap_or_default() else {
                        return Err(Error::invalid("short RGB plane"));
                    };
                    write!(buf, "\x1b[{code};2;{r};{g};{b}m")?;
                }
                write!(buf, "▀")?;
            }
            writeln!(buf, "\x1b[0m")?;
        }
        let mut out = io::stdout().lock();
        out.write_all(&buf)?;
        out.flush()?;
        Ok(())
    }
}
