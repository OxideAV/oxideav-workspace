//! Device ids are opaque within a backend. Only the first colon of
//! "backend:id" belongs to the player (ALSA ids often contain colons).

use oxideav_core::{Error, Result};

#[derive(Clone, Copy)]
pub(crate) struct AudioOutput<'a> {
    pub driver: &'a str,
    #[cfg(feature = "sysaudio")]
    pub device: Option<&'a str>,
    #[cfg(feature = "sysaudio")]
    pub buffer_frames: Option<u32>,
}

impl<'a> AudioOutput<'a> {
    pub fn new(
        driver: &'a str,
        device: Option<&'a str>,
        buffer_frames: Option<u32>,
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
        if device.is_some() || buffer_frames.is_some() {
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
        let driver = if driver == "auto" && buffer_frames.is_some() {
            "sysaudio"
        } else {
            driver
        };
        Ok(Self {
            driver,
            #[cfg(feature = "sysaudio")]
            device,
            #[cfg(feature = "sysaudio")]
            buffer_frames,
        })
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
    fn options_require_matching_output_drivers() {
        assert!(AudioOutput::new("alsa", Some("pulse:headset"), None).is_err());
        assert!(AudioOutput::new("none", None, Some(256)).is_err());
        for invalid in ["no-driver", "pulse:", ":foo", "auto:default", "hash:one"] {
            assert!(AudioOutput::new("auto", Some(invalid), None).is_err());
        }
        assert_eq!(AudioOutput::new("auto", None, None).unwrap().driver, "auto");
    }

    #[cfg(feature = "sysaudio")]
    #[test]
    fn native_request_preserves_colons_and_buffer_hint() {
        for driver in ["auto", "sysaudio", "alsa"] {
            let output =
                AudioOutput::new(driver, Some("alsa:hw:CARD=PCH,DEV=0"), Some(256)).unwrap();
            assert_eq!(output.driver, "alsa");
            assert_eq!(output.device, Some("hw:CARD=PCH,DEV=0"));
            assert_eq!(output.buffer_frames, Some(256));
        }
    }
}
