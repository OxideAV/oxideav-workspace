//! True-colour video drawn with half-block characters on stdout.
//!
//! Needs only a terminal that understands 24-bit ANSI colour, so it works
//! over SSH and on machines without a window system. The picture is sized
//! from `COLUMNS` and `LINES`.

use std::io::{self, Write};

use oxideav_core::{CodecParameters, Error, PixelFormat, Result, VideoFrame, VideoPlane};
use oxideav_pixfmt::{ConvertOptions, FrameInfo, convert};

use super::engine::VideoEngine;
use super::video_convert::checked_plane;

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
        let cols = (dimension("COLUMNS", 80) as u64)
            .min(lines as u64 * 2 * w as u64 / h as u64)
            .max(1) as usize;
        let rows = (cols as u64 * h as u64 / w as u64)
            .max(1)
            .div_ceil(2)
            .min(lines as u64) as usize;
        let plane = preview(frame, self.0, cols, rows * 2)?;
        let buf = render(&plane, cols, rows);
        let mut out = io::stdout().lock();
        out.write_all(&buf)?;
        out.flush()?;
        Ok(())
    }
}

// The terminal displays at most 511 × 1022 samples. Select those positions
// before colour conversion for common formats. Each subsampled chroma
// coordinate follows its original luma position, including the odd edges.
fn preview(frame: &VideoFrame, info: FrameInfo, cols: usize, lines: usize) -> Result<VideoPlane> {
    use PixelFormat as P;
    let (w, h) = (info.width as usize, info.height as usize);
    let axis = |size: usize, count: usize| -> Vec<usize> {
        (0..count)
            .map(|i| (i as u64 * size as u64 / count as u64) as usize)
            .collect()
    };
    let xs = axis(w, cols);
    let ys = axis(h, lines);
    let gather = |f: &VideoFrame, index, bytes: usize, dx: u32, dy: u32| -> Result<VideoPlane> {
        let width = w.div_ceil(1 << dx);
        let row_bytes = width
            .checked_mul(bytes)
            .ok_or_else(|| Error::invalid("row too wide"))?;
        let plane = checked_plane(f, index, row_bytes, h.div_ceil(1 << dy))?;
        let stride = cols * bytes;
        let mut data = Vec::with_capacity(stride * lines);
        for y in &ys {
            let start = (y >> dy) * plane.stride;
            let row = &plane.data[start..start + row_bytes];
            if bytes == 1 {
                data.extend(xs.iter().map(|x| row[x >> dx]));
            } else {
                for x in &xs {
                    let at = (x >> dx) * bytes;
                    data.extend_from_slice(&row[at..at + bytes]);
                }
            }
        }
        Ok(VideoPlane { stride, data })
    };

    if info.format == P::Rgb24 {
        return gather(frame, 0, 3, 0, 0);
    }
    let opts = ConvertOptions::default();
    let (layout, planes) = match info.format {
        fmt @ (P::Rgba | P::Bgra | P::Gray8 | P::Bgr24) => {
            let bytes = match fmt {
                P::Gray8 => 1,
                P::Bgr24 => 3,
                _ => 4,
            };
            (fmt, vec![gather(frame, 0, bytes, 0, 0)?])
        }
        fmt @ (P::Yuv420P | P::Yuv422P | P::Yuv444P | P::YuvJ420P | P::YuvJ422P | P::YuvJ444P) => {
            let (dx, dy) = fmt.chroma_subsampling().unwrap();
            let full = matches!(fmt, P::YuvJ420P | P::YuvJ422P | P::YuvJ444P);
            (
                if full { P::YuvJ444P } else { P::Yuv444P },
                vec![
                    gather(frame, 0, 1, 0, 0)?,
                    gather(frame, 1, 1, dx, dy)?,
                    gather(frame, 2, 1, dx, dy)?,
                ],
            )
        }
        _ => {
            let rgb = convert(frame, info, P::Rgb24, &opts)?;
            return gather(&rgb, 0, 3, 0, 0);
        }
    };
    let mut small = VideoFrame {
        pts: frame.pts,
        planes,
    };
    if let Some(signal) = frame.color_signal() {
        small.set_color_signal(signal);
    }
    if let Some(bits) = frame.significant_bits() {
        small.set_significant_bits(bits.to_vec());
    }
    let size = FrameInfo::new(layout, cols as u32, lines as u32);
    convert(&small, size, P::Rgb24, &opts)?
        .planes
        .into_iter()
        .next()
        .ok_or_else(|| Error::invalid("missing preview plane"))
}

// A busy frame needs six decimal values per cell. Keep their conversion
// in this loop instead of building a formatter for every escape.
fn component(buf: &mut Vec<u8>, value: u8) {
    buf.push(b';');
    if value >= 100 {
        buf.push(b'0' + value / 100);
    }
    if value >= 10 {
        buf.push(b'0' + value / 10 % 10);
    }
    buf.push(b'0' + value % 10);
}

fn render(plane: &VideoPlane, cols: usize, rows: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(cols * rows * 42);
    buf.extend_from_slice(b"\x1b[H");
    for y in 0..rows {
        let mut last = [None, None];
        for x in 0..cols {
            for (half, color) in last.iter_mut().enumerate() {
                let start = (2 * y + half) * plane.stride + x * 3;
                let pixel = &plane.data[start..start + 3];
                if *color != Some(pixel) {
                    buf.extend_from_slice(if half == 0 {
                        b"\x1b[38;2"
                    } else {
                        b"\x1b[48;2"
                    });
                    for &value in pixel {
                        component(&mut buf, value);
                    }
                    buf.push(b'm');
                    *color = Some(pixel);
                }
            }
            buf.extend_from_slice("▀".as_bytes());
        }
        buf.extend_from_slice(b"\x1b[0m\n");
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::{ColorSignal, PixelFormat as P};

    #[test]
    fn previews_match_full_conversion_then_sampling() {
        let (w, h) = (17, 9);
        for fmt in [
            P::Yuv420P,
            P::YuvJ420P,
            P::Yuv422P,
            P::YuvJ422P,
            P::Yuv444P,
            P::YuvJ444P,
            P::Gray8,
            P::Rgb24,
            P::Rgba,
            P::Bgr24,
            P::Bgra,
            P::Nv12,
        ] {
            let planes = (0..fmt.plane_count())
                .map(|index| {
                    let stride = fmt.plane_row_bytes(index, w).unwrap() + 5;
                    let (_, rows) = fmt.plane_dimensions(index, w, h).unwrap();
                    let data = (0..stride * rows as usize)
                        .map(|i| (i * 37 + index * 77) as u8)
                        .collect();
                    VideoPlane { stride, data }
                })
                .collect();
            let mut frame = VideoFrame { pts: None, planes };
            let info = FrameInfo::new(fmt, w, h);
            for tagged in [false, true] {
                if tagged {
                    frame.set_color_signal(ColorSignal::from_code_points(1, 1, 1, true));
                }
                let rgb = convert(&frame, info, P::Rgb24, &ConvertOptions::default()).unwrap();
                let reference = &rgb.planes[0];
                for (cols, lines) in [(6, 4), (23, 14), (1, 2)] {
                    let small = preview(&frame, info, cols, lines).unwrap();
                    for y in 0..lines {
                        for x in 0..cols {
                            let at = (y * h as usize / lines) * reference.stride
                                + (x * w as usize / cols) * 3;
                            let to = y * small.stride + x * 3;
                            assert_eq!(
                                &small.data[to..to + 3],
                                &reference.data[at..at + 3],
                                "{fmt:?} tagged={tagged}, ({x},{y})"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn row_resets_and_independent_foreground_and_background_changes() {
        let plane = VideoPlane {
            stride: 9,
            data: [
                1, 20, 203, 1, 20, 203, 4, 5, 6, 255, 100, 0, 99, 0, 8, 99, 0, 8,
            ]
            .repeat(2),
        };
        let row =
            "\x1b[38;2;1;20;203m\x1b[48;2;255;100;0m▀\x1b[48;2;99;0;8m▀\x1b[38;2;4;5;6m▀\x1b[0m\n";
        assert_eq!(render(&plane, 3, 2), format!("\x1b[H{row}{row}").as_bytes());
        for value in 0..=255 {
            let mut buf = vec![];
            component(&mut buf, value);
            assert_eq!(buf, format!(";{value}").as_bytes());
        }
    }
}
