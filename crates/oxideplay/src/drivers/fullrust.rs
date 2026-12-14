//! Display without a window system or dynamic loader on fullrust Linux.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::fullrust::syscall::{nr, syscall3};
use std::time::Duration;

use oxideav_core::{
    AudioFrame, CodecParameters, Error, PixelFormat, Result, SampleFormat, VideoFrame,
};
use oxideav_pixfmt::{ConvertOptions, FrameInfo, convert};

use super::audio_convert::{resample_linear, to_f32_interleaved};
use super::engine::{AudioEngine, VideoEngine};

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

/// Blocking writes supply backpressure without a userspace audio server.
pub struct Oss {
    device: File,
    rate: u32,
    source_rate: u32,
    channels: u16,
    format: SampleFormat,
    frames: u64,
    volume: f32,
}

impl Oss {
    pub fn open(rate: u32, channels: u16) -> io::Result<Self> {
        let device = OpenOptions::new().write(true).open("/dev/dsp")?;
        // Linux soundcard.h uses _IOWR('P', n, int) for these controls.
        let configure = |n: usize, mut value: i32| -> io::Result<i32> {
            // SAFETY: these three OSS controls accept one live, writable int.
            // The fd remains open until the synchronous ioctl returns.
            unsafe {
                syscall3(
                    nr::IOCTL,
                    device.as_raw_fd() as usize,
                    0xc004_5000 | n,
                    (&raw mut value) as usize,
                )?;
            }
            Ok(value)
        };
        if configure(5, 0x10)? != 0x10 || configure(6, 2)? != 2 {
            return Err(io::Error::other("OSS requires S16_LE stereo"));
        }
        let actual_rate = configure(2, rate as i32)?;
        if !(1..=384_000).contains(&actual_rate) {
            return Err(io::Error::other("invalid OSS sample rate"));
        }
        Ok(Self {
            device,
            rate: actual_rate as u32,
            source_rate: rate,
            channels,
            format: SampleFormat::F32,
            frames: 0,
            volume: 1.0,
        })
    }
}

impl AudioEngine for Oss {
    fn info(&self) -> String {
        format!("OSS /dev/dsp @ {} Hz stereo S16_LE", self.rate)
    }

    fn set_source_audio_params(&mut self, p: &CodecParameters) {
        self.source_rate = p.sample_rate.filter(|r| *r > 0).unwrap_or(self.source_rate);
        self.channels = p.resolved_channels().unwrap_or(self.channels);
        self.format = p.sample_format.unwrap_or(self.format);
    }

    fn queue(&mut self, frame: &AudioFrame) -> Result<()> {
        let mut pcm = to_f32_interleaved(frame, self.format, self.channels, 2);
        if self.source_rate != self.rate {
            pcm = resample_linear(&pcm, self.source_rate, self.rate, 2);
        }
        let bytes: Vec<_> = pcm
            .iter()
            .flat_map(|s| ((s * self.volume * 32768.0) as i16).to_le_bytes())
            .collect();
        self.device.write_all(&bytes)?;
        self.frames += (pcm.len() / 2) as u64;
        Ok(())
    }

    fn master_clock_pos(&self) -> Duration {
        Duration::from_secs_f64(self.frames as f64 / self.rate as f64)
    }

    fn set_paused(&mut self, _paused: bool) {}

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::OwnedFd;

    #[test]
    fn oss_writes_scaled_stereo_pcm_and_counts_frames_without_a_device() {
        let (mut capture, sink) = io::pipe().unwrap();
        let mut audio = Oss {
            device: File::from(OwnedFd::from(sink)),
            rate: 8000,
            source_rate: 8000,
            channels: 1,
            format: SampleFormat::S16,
            frames: 0,
            volume: 1.0,
        };
        audio.set_volume(0.5);
        audio
            .queue(&AudioFrame {
                samples: 2,
                pts: None,
                data: vec![vec![0x00, 0x40, 0x00, 0x80]],
            })
            .unwrap();
        assert_eq!(audio.master_clock_pos(), Duration::from_micros(250));
        drop(audio);
        let mut pcm = Vec::new();
        capture.read_to_end(&mut pcm).unwrap();
        assert_eq!(pcm, [0, 0x20, 0, 0x20, 0, 0xc0, 0, 0xc0]);
    }
}
