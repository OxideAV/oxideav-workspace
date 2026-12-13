//! Check the actual CLI build, including its default meta presets.

use std::process::Command;

#[test]
fn info_finds_bundled_audio_and_video_codecs() {
    for codec in [
        "cook", "dts", "midi", "wavpack", "evc", "indeo3", "indeo5", "lagarith", "vc2",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_oxideav"))
            .args(["info", codec])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "info {codec} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line == format!("Codec: {codec}"))
        );
    }
}
