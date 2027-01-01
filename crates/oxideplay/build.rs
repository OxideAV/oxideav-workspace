//! Turns the window features into cfgs that only hold where winit and
//! wgpu support the platform.
//!
//! Neither crate builds for `target_os = "fullrust"`. There the `winit`,
//! `egui` and `viewer-gpu` features compile nothing, their dependencies are
//! left out by `Cargo.toml`, and SDL2 provides the window instead. Code
//! gates on `oxideplay_winit`, `oxideplay_egui` and `oxideplay_viewer_gpu`
//! rather than on the features themselves.

use std::env;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let windowing = env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("fullrust");
    for (feature, cfg) in [
        ("WINIT", "oxideplay_winit"),
        ("WINIT", "oxideplay_egui"),
        ("VIEWER_GPU", "oxideplay_viewer_gpu"),
    ] {
        if windowing && env::var_os(format!("CARGO_FEATURE_{feature}")).is_some() {
            println!("cargo::rustc-cfg={cfg}");
        }
    }
}
