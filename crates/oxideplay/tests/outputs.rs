//! Exercise the real player process without touching a physical device.

use std::process::{Command, Output};

fn play(options: &[&str]) -> Output {
    let clip = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../oxideav-cli/tests/fixtures/h264_64x48_two_flac.mkv");
    Command::new(env!("CARGO_BIN_EXE_oxideplay"))
        .env("SDL_AUDIODRIVER", "dummy")
        .env("SDL_VIDEODRIVER", "dummy")
        .args(["--no-hwaccel", "--threads", "2"])
        .args(options)
        .arg(clip)
        .output()
        .unwrap()
}

#[test]
fn hash_outputs_report_the_selected_streams_and_drain_every_frame() {
    let output = play(&["--ao", "hash", "--vo", "hash"]);
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    let line = |driver: &str| {
        log.lines()
            .find(|s| s.trim_start().starts_with(driver))
            .unwrap()
    };
    assert!(line("ao:").contains("8000 Hz 1ch"), "{log}");
    assert!(line("vo:").contains("64x48"), "{log}");
    assert!(line("hash:vo:").contains("(10 frames)"), "{log}");
    assert!(
        line("hash:ao:").contains("(8000 samples per channel)"),
        "{log}"
    );

    let video = play(&["--ao", "none", "--vo", "hash"]);
    let only = String::from_utf8_lossy(&video.stderr);
    assert!(video.status.success(), "{only}");
    assert!(only.lines().any(|s| s == line("hash:vo:")), "{only}");
    assert!(!only.contains("hash:ao:"), "{only}");
}

#[cfg(all(feature = "sdl2", target_os = "linux"))]
#[test]
fn dummy_sdl_devices_play_audio_and_video_together() {
    let output = play(&["--ao", "sdl2", "--vo", "sdl2", "--mute"]);
    let log = String::from_utf8_lossy(&output.stderr);
    if log.contains("SDL2 library not found at runtime") {
        eprintln!("Skipping virtual SDL playback because libSDL2 is unavailable");
        return;
    }
    assert!(output.status.success(), "{log}");
    assert!(log.contains("vo: sdl2"), "{log}");
    assert!(log.contains("ao: sdl2"), "{log}");
}

/// Set OXIDEPLAY_TEST_DISPLAY to a private X11 display (for example,
/// Xvfb's :99) on a machine with a wgpu adapter. Keep normal test
/// runs independent of the user's desktop.
#[cfg(all(oxideplay_egui, target_os = "linux"))]
#[test]
fn winit_plays_a_subtitled_clip_on_a_virtual_display() {
    let Some(display) = std::env::var_os("OXIDEPLAY_TEST_DISPLAY") else {
        eprintln!("Skipping winit playback without OXIDEPLAY_TEST_DISPLAY");
        return;
    };
    let output = Command::new(env!("CARGO_BIN_EXE_oxideplay"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("DISPLAY", display)
        .env_remove("WAYLAND_DISPLAY")
        .args([
            "--no-hwaccel",
            "--ao",
            "none",
            "--vo",
            "winit",
            "--subtitles",
            "tests/fixtures/window.vtt",
            "--subtitle-delay",
            "-100",
            "../oxideav-cli/tests/fixtures/h264_64x48_two_flac.mkv",
        ])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    assert!(
        log.contains("vo: winit+wgpu") && log.contains("surface:"),
        "{log}"
    );
}

#[test]
fn second_audio_track_plays_at_its_own_rate() {
    let selected = play(&["--ao", "hash", "--vo", "none", "--audio-stream", "2"]);
    let log = String::from_utf8_lossy(&selected.stderr);
    assert!(selected.status.success(), "{log}");
    assert!(
        log.contains("16000 Hz") && log.contains("hash:ao:"),
        "{log}"
    );
    assert!(!log.contains("hash:vo:"), "{log}");

    let probe = play(&["--dry-run", "--audio-stream", "2", "--video-stream", "0"]);
    let listing = String::from_utf8_lossy(&probe.stdout);
    assert!(probe.status.success(), "{probe:?}");
    assert!(
        listing.contains("Selected: Audio stream #2")
            && listing.contains("Selected: Video stream #0"),
        "{listing}"
    );
    let missing = play(&["--dry-run", "--audio-stream", "0"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no Audio stream #0"));
}

#[test]
fn frame_sources_support_track_selection_and_dry_run() {
    let run = |options: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_oxideplay"))
            .args(["--no-hwaccel", "--video-stream", "0"])
            .args(options)
            .arg("generate://xc?color=blue&w=64&h=48")
            .output()
            .unwrap()
    };
    let info = run(&["--dry-run"]);
    let text = String::from_utf8_lossy(&info.stdout);
    assert!(info.status.success(), "{info:?}");
    assert!(
        text.contains("Format: frames")
            && text.contains("64x48")
            && text.contains("Selected: Video stream #0"),
        "{text}"
    );
    let play = run(&["--vo", "hash", "--ao", "none"]);
    let log = String::from_utf8_lossy(&play.stderr);
    assert!(
        play.status.success() && log.contains("hash:vo:") && log.contains("(1 frame)"),
        "{log}"
    );
}
