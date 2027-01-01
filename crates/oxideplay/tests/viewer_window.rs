//! Optional Linux desktop tests. Use a private Xvfb display and xdotool.
//! Wait for an actual HUD title, which is only set on presentation.
#![cfg(all(target_os = "linux", oxideplay_winit))]

use std::process::Command;
use std::time::{Duration, Instant};

fn exercise(driver: &str, renderer: &str) {
    let Some(display) = std::env::var_os("OXIDEPLAY_TEST_DISPLAY") else {
        eprintln!("Skipping window test without OXIDEPLAY_TEST_DISPLAY");
        return;
    };
    let mut player = Command::new(env!("CARGO_BIN_EXE_oxideplay"))
        .env("DISPLAY", &display)
        .env("SDL_VIDEODRIVER", "x11")
        .env_remove("WAYLAND_DISPLAY")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "--vo",
            driver,
            "--renderer",
            renderer,
            "tests/fixtures/window-quad.stl",
        ])
        .spawn()
        .unwrap();
    let xdo = |args: &[&str]| {
        Command::new("xdotool")
            .env("DISPLAY", &display)
            .args(args)
            .output()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut selected = renderer;
    let mut sent_quit = false;
    loop {
        if let Some(status) = player.try_wait().unwrap() {
            assert!(
                status.success() && sent_quit,
                "{driver} exited early or failed: {status}"
            );
            break;
        }
        if Instant::now() >= deadline {
            let _ = player.kill();
            let _ = player.wait();
            panic!("{driver} did not present {selected} or exit in time");
        }
        std::thread::sleep(Duration::from_millis(100));
        if sent_quit {
            continue;
        }
        let pattern = format!("window-quad[.]stl .*{selected} ");
        let Ok(search) = xdo(&["search", "--onlyvisible", "--name", &pattern]) else {
            let _ = player.kill();
            let _ = player.wait();
            panic!("window integration tests require xdotool");
        };
        if !search.status.success() {
            continue;
        }
        let id = String::from_utf8_lossy(&search.stdout);
        let Some(id) = id.lines().next() else {
            continue;
        };
        let cycle = selected == "scanline";
        let key = if cycle { "b" } else { "q" };
        if xdo(&["windowfocus", id, "key", "h", "p", "a", "r", key])
            .is_ok_and(|o| o.status.success())
        {
            if cycle {
                selected = "raycast";
            } else {
                sent_quit = true;
            }
        }
    }
}

#[test]
fn model_windows_present_the_selected_renderer() {
    exercise("winit", "scanline");
    #[cfg(oxideplay_viewer_gpu)]
    exercise("winit", "gpu");
    #[cfg(feature = "sdl2")]
    exercise("sdl2", "scanline");
}
