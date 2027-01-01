//! Device ids are opaque within a backend. Only the first colon of
//! "backend:id" belongs to the player (ALSA ids often contain colons).

use oxideav_core::{Error, Result};

#[derive(Clone, Copy)]
pub(crate) enum BufferHint {
    Frames(u32),
    Millis(u32),
}

#[derive(Clone, Copy)]
pub(crate) struct AudioOutput<'a> {
    pub driver: &'a str,
    #[cfg(feature = "sysaudio")]
    pub device: Option<&'a str>,
    #[cfg(feature = "sysaudio")]
    buffer: Option<BufferHint>,
}

impl<'a> AudioOutput<'a> {
    pub fn new(
        driver: &'a str,
        device: Option<&'a str>,
        buffer: Option<BufferHint>,
    ) -> Result<Self> {
        let (driver, device) = match device {
            Some(qualified) => {
                let (backend, id) = qualified.split_once(':').ok_or_else(|| {
                    Error::invalid("--audio-device expects DRIVER:ID from --list-audio-devices")
                })?;
                if id.is_empty() || backend.is_empty() || matches!(backend, "auto" | "sysaudio") {
                    return Err(Error::invalid(
                        "--audio-device needs a driver name and a nonempty id",
                    ));
                }
                if !matches!(driver, "auto" | "sysaudio") && driver != backend {
                    return Err(Error::invalid(format!(
                        "--audio-device selects '{backend}', conflicting with --ao {driver}"
                    )));
                }
                (backend, Some(id))
            }
            None => (driver, None),
        };
        if matches!(buffer, Some(BufferHint::Frames(0) | BufferHint::Millis(0))) {
            return Err(Error::invalid("audio buffer size must be positive"));
        }
        if device.is_some() || buffer.is_some() {
            if !cfg!(feature = "sysaudio") {
                return Err(Error::unsupported(
                    "audio device selection requires the sysaudio feature",
                ));
            }
            if matches!(driver, "hash" | "none" | "null" | "sdl2") {
                return Err(Error::invalid(format!(
                    "--ao {driver} does not accept sysaudio device options"
                )));
            }
        }
        // An explicit buffer request must reach a native output. Don't
        // silently fall back to SDL or a disabled audio stream.
        let driver = if driver == "auto" && buffer.is_some() {
            "sysaudio"
        } else {
            driver
        };
        Ok(Self {
            driver,
            #[cfg(feature = "sysaudio")]
            device,
            #[cfg(feature = "sysaudio")]
            buffer,
        })
    }

    #[cfg(feature = "sysaudio")]
    pub fn stream_request(
        self,
        rate: u32,
        channels: u16,
    ) -> Result<oxideav_sysaudio::StreamRequest> {
        let mut req = oxideav_sysaudio::StreamRequest::new(rate, channels);
        match self.buffer {
            Some(BufferHint::Frames(n)) => req = req.with_buffer_frames(Some(n)),
            Some(BufferHint::Millis(ms)) => {
                req = req
                    .with_buffer_duration(std::time::Duration::from_millis(ms.into()))
                    .map_err(|e| Error::invalid(format!("--audio-buffer-ms: {e}")))?;
                if req.buffer_frames.is_some_and(|frames| frames > 1_048_576) {
                    return Err(Error::invalid(
                        "--audio-buffer-ms exceeds 1048576 frames at this sample rate",
                    ));
                }
            }
            None => {}
        }
        if let Some(id) = self.device {
            req = req.with_device(id);
        }
        Ok(req)
    }
}

#[cfg(feature = "sysaudio")]
pub fn list(driver: &str, json: bool) -> Result<()> {
    let all = matches!(driver, "auto" | "sysaudio");
    let drivers = if all {
        oxideav_sysaudio::drivers()
    } else {
        vec![
            oxideav_sysaudio::driver_by_name(driver)
                .ok_or_else(|| Error::invalid(format!("unknown sysaudio driver '{driver}'")))?,
        ]
    };
    let mut devices = vec![];
    for backend in drivers {
        let name = backend.name();
        let endpoints = match backend.output_devices() {
            Ok(devices) => devices,
            Err(e) if all => {
                eprintln!("oxideplay: {name}: {e}");
                continue;
            }
            Err(e) => return Err(Error::other(e.to_string())),
        };
        for device in endpoints {
            let format = backend.preferred_format(Some(&device)).ok().flatten();
            let id = format!("{name}:{}", device.id);
            if json {
                devices.push(serde_json::json!({
                    "id": id, "driver": name, "name": device.name, "default": device.is_default,
                    "sample_rate": format.as_ref().map(|f| f.sample_rate),
                    "channels": format.as_ref().map(|f| f.channels),
                }));
            } else {
                let marker = if device.is_default { '*' } else { ' ' };
                let spec = format
                    .map(|f| format!("  {} Hz, {} ch", f.sample_rate, f.channels))
                    .unwrap_or_default();
                println!("{marker} {id}  {}{spec}", device.name);
            }
        }
    }
    if json {
        println!("{}", serde_json::Value::Array(devices));
    }
    Ok(())
}

#[cfg(not(feature = "sysaudio"))]
pub fn list(_: &str, _: bool) -> Result<()> {
    Err(Error::unsupported(
        "audio device discovery requires the sysaudio feature",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_does_not_require_or_consume_a_media_path() {
        use clap::Parser;
        for (flag, mode) in [
            ("--list-audio-devices", "text"),
            ("--list-audio-devices=json", "json"),
        ] {
            let args = crate::Cli::try_parse_from(["oxideplay", flag]).unwrap();
            assert_eq!(args.list_audio_devices.as_deref(), Some(mode));
            assert!(crate::Cli::try_parse_from(["oxideplay", flag, "test.wav"]).is_err());
        }
        assert!(
            crate::Cli::try_parse_from(["oxideplay", "--audio-buffer-frames", "0", "test.wav"])
                .is_err()
        );
        assert!(crate::Cli::try_parse_from(["oxideplay"]).is_err());
    }

    #[test]
    fn period_arguments_are_exclusive_and_require_native_output() {
        use clap::Parser;
        for args in [
            &["--audio-buffer-ms", "0", "clip.wav"][..],
            &[
                "--audio-buffer-ms",
                "5",
                "--audio-buffer-frames",
                "256",
                "clip.wav",
            ],
            &["--list-audio-devices", "--audio-buffer-ms", "5"],
        ] {
            assert!(
                crate::Cli::try_parse_from(
                    std::iter::once("oxideplay").chain(args.iter().copied())
                )
                .is_err()
            );
        }
        let args = crate::Cli::try_parse_from(["oxideplay", "--audio-buffer-ms", "5", "clip.wav"])
            .unwrap();
        assert_eq!(args.audio_buffer_ms, Some(5));
        assert!(AudioOutput::new("sdl2", None, Some(BufferHint::Millis(5))).is_err());
    }

    #[cfg(feature = "sysaudio")]
    #[test]
    fn period_uses_requested_rate_and_keeps_device_id() {
        let hint = Some(BufferHint::Millis(5));
        let auto = AudioOutput::new("auto", None, hint).unwrap();
        assert_eq!(auto.driver, "sysaudio");
        let audio = AudioOutput::new("auto", Some("alsa:hw:0"), hint).unwrap();
        let req = audio.stream_request(44_100, 6).unwrap();
        assert_eq!(req.buffer_frames, Some(221));
        assert_eq!(req.device.as_deref(), Some("hw:0"));
        assert_eq!(req.channels, 6);
        assert_eq!(
            audio.stream_request(48_000, 2).unwrap().buffer_frames,
            Some(240)
        );
        assert!(audio.stream_request(0, 2).is_err());
        assert!(audio.stream_request(u32::MAX, 2).is_err());
    }

    #[test]
    fn options_require_matching_output_drivers() {
        assert!(AudioOutput::new("alsa", Some("pulse:headset"), None).is_err());
        assert!(AudioOutput::new("none", None, Some(BufferHint::Frames(256))).is_err());
        for invalid in ["no-driver", "pulse:", ":foo", "auto:default", "hash:one"] {
            assert!(AudioOutput::new("auto", Some(invalid), None).is_err());
        }
        assert_eq!(AudioOutput::new("auto", None, None).unwrap().driver, "auto");
    }

    #[cfg(feature = "sysaudio")]
    #[test]
    fn native_request_preserves_colons_and_buffer_hint() {
        for driver in ["auto", "sysaudio", "alsa"] {
            let output = AudioOutput::new(
                driver,
                Some("alsa:hw:CARD=PCH,DEV=0"),
                Some(BufferHint::Frames(256)),
            )
            .unwrap();
            assert_eq!(output.driver, "alsa");
            assert_eq!(output.device, Some("hw:CARD=PCH,DEV=0"));
            assert_eq!(
                output.stream_request(48_000, 2).unwrap().buffer_frames,
                Some(256)
            );
        }
    }
}
