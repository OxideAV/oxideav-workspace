//! The player's probe path uses the same HLS choices as playback.
#[test]
fn dry_run_selects_the_requested_variant() {
    let master = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../oxideav-hls/tests/fixtures/fmp4/master.m3u8");
    for (idx, size) in [("0", "64x48"), ("1", "96x72"), ("99", "96x72")] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_oxideplay"))
            .args(["--dry-run", "--hls-variant", idx])
            .arg(&master)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(size), "{idx}: {stdout}");
    }
}
