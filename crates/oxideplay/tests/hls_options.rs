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

#[cfg(not(target_os = "fullrust"))]
#[allow(dead_code)]
#[path = "../../oxideav-tests/src/http_fixture.rs"]
mod http_fixture;

#[cfg(not(target_os = "fullrust"))]
#[test]
fn dry_run_fetches_only_the_initial_media_segment() {
    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../oxideav-hls/tests/fixtures");
    let server = http_fixture::FixtureServer::start(fixtures);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_oxideplay"))
        .args(["--no-hwaccel", "--dry-run", "--hls-read-ahead", "3"])
        .arg(server.url("/plain/ts/media.m3u8"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let paths: Vec<_> = server
        .seen()
        .into_iter()
        .map(|r| r.path)
        .filter(|p| p.ends_with(".ts"))
        .collect();
    assert_eq!(paths, ["/plain/ts/s0.ts"]);
}

#[cfg(not(target_os = "fullrust"))]
#[test]
fn playback_reuses_the_playlist_and_first_segment() {
    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../oxideav-hls/tests/fixtures");
    let mut digests = None;
    for (ahead, buffer) in [("0", "0"), ("1", "1"), ("3", "64")] {
        let server = http_fixture::FixtureServer::start(fixtures.clone());
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_oxideplay"))
            .args([
                "--no-hwaccel",
                "--vo",
                "hash",
                "--ao",
                "hash",
                "--hls-read-ahead",
                ahead,
                "--buffer-mib",
                buffer,
            ])
            .arg(server.url("/plain/ts/media.m3u8"))
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
        let hashes: Vec<_> = log
            .lines()
            .filter(|s| s.starts_with("hash:"))
            .map(str::to_owned)
            .collect();
        assert_eq!(hashes.len(), 2, "{log}");
        assert_eq!(digests.get_or_insert_with(|| hashes.clone()), &hashes);
        let mut paths: Vec<_> = server.seen().into_iter().map(|r| r.path).collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "/plain/ts/media.m3u8",
                "/plain/ts/s0.ts",
                "/plain/ts/s1.ts",
                "/plain/ts/s2.ts",
                "/plain/ts/s3.ts"
            ]
        );
    }
}
