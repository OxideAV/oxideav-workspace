//! `oxideav` over an HLS input, on disk and over HTTP: `probe`,
//! `transcode`, `remux` and a `run` job (whose inputs the pipeline
//! opens on its own threads).
//!
//! The ladders are the fixtures `oxideav-hls` vendors; the HTTP legs
//! talk to a loopback server started here. What comes out is held
//! against the same commands run on the segments joined into one file.

mod common;
#[allow(dead_code)]
#[path = "../../oxideav-tests/src/http_fixture.rs"]
mod http_fixture;

use std::path::PathBuf;

use common::*;
use http_fixture::FixtureServer;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../oxideav-hls/tests/fixtures")
}

fn local(rel: &str) -> String {
    fixtures().join(rel).to_str().unwrap().to_owned()
}

/// The higher variant of the fragmented-MP4 ladder as one file.
fn joined_mp4(name: &str) -> String {
    let out = scratch_file("hls", name);
    let mut bytes = Vec::new();
    for part in [
        "init_high.mp4",
        "high_0.m4s",
        "high_1.m4s",
        "high_2.m4s",
        "high_3.m4s",
    ] {
        bytes.extend(std::fs::read(fixtures().join("fmp4").join(part)).unwrap());
    }
    std::fs::write(&out, bytes).unwrap();
    out.to_str().unwrap().to_owned()
}

fn transcode_to_y4m(input: &str, name: &str) -> Vec<u8> {
    let out = scratch_file("hls", name);
    let r = oxideav(&["--no-hwaccel", "transcode", input, out.to_str().unwrap()]);
    assert!(r.ok, "transcode {input}: {}", r.stderr);
    std::fs::read(&out).unwrap()
}

#[test]
fn probe_names_the_streams_of_a_ladder() {
    let server = FixtureServer::start(fixtures());
    for input in [
        local("fmp4/master.m3u8"),
        server.url("/plain/fmp4/master.m3u8"),
        server.url("/moved/fmp4/master.m3u8"),
    ] {
        let r = oxideav(&["probe", &input]);
        assert!(r.ok, "probe {input}: {}", r.stderr);
        for line in [
            "Format: hls",
            "Duration: 00:00:04.00",
            "Stream #0 [Video]  codec=h264",
            "video 96x72",
            "Stream #1 [Audio]  codec=aac",
            "audio 1ch @ 22050 Hz",
        ] {
            assert!(
                r.stdout.contains(line),
                "{input}: no {line:?} in\n{}",
                r.stdout
            );
        }
    }
    // A media playlist of transport stream segments, under AES-128.
    let r = oxideav(&["probe", &server.url("/plain/aes/media.m3u8")]);
    assert!(r.ok, "{}", r.stderr);
    assert!(r.stdout.contains("Format: hls"), "{}", r.stdout);
    assert!(r.stdout.contains("video 64x48"), "{}", r.stdout);
    // The server refuses HEAD: nothing asked for one.
    assert!(server.seen().iter().all(|r| r.method == "GET"));

    // What is not there is an error that says so.
    let r = oxideav(&["probe", &server.url("/plain/fmp4/absent.m3u8")]);
    assert!(!r.ok);
    assert!(r.stderr.contains("404"), "{}", r.stderr);
}

#[test]
fn transcode_gives_the_pictures_of_the_joined_file() {
    let server = FixtureServer::start(fixtures());
    let want = transcode_to_y4m(&joined_mp4("joined.mp4"), "joined.y4m");
    assert!(want.len() > 20 * 96 * 72, "20 pictures of 96x72");
    let on_disk = transcode_to_y4m(&local("fmp4/master.m3u8"), "disk.y4m");
    assert!(on_disk == want, "from disk");
    let over_http = transcode_to_y4m(&server.url("/moved/fmp4/master.m3u8"), "http.y4m");
    assert!(over_http == want, "over HTTP");
}

/// A `run` job: the executor opens the input itself, on its threads.
#[test]
fn a_job_reads_an_hls_input() {
    let server = FixtureServer::start(fixtures());
    let want = transcode_to_y4m(&joined_mp4("joined_for_job.mp4"), "joined_for_job.y4m");
    for (name, input) in [
        ("job_disk.y4m", local("fmp4/master.m3u8")),
        ("job_http.y4m", server.url("/moved/fmp4/master.m3u8")),
    ] {
        let out = scratch_file("hls", name);
        let job = format!(
            r#"{{"{}": {{"video": [{{"from": "{}", "codec": "rawvideo"}}]}}}}"#,
            out.to_str().unwrap().replace('\\', "/"),
            input.replace('\\', "/")
        );
        let r = oxideav(&["--no-hwaccel", "run", "--inline", &job]);
        assert!(r.ok, "run {input}: {}", r.stderr);
        assert!(std::fs::read(&out).unwrap() == want, "{input}");
    }
}

/// Remuxing copies the packets: the transport stream ladder into
/// Matroska, the same from its AES-128 twin.
#[test]
fn remux_copies_the_packets() {
    let server = FixtureServer::start(fixtures());
    let mut outputs = Vec::new();
    for (name, input) in [
        ("clear.mkv", local("ts/media.m3u8")),
        ("aes.mkv", server.url("/plain/aes/media.m3u8")),
    ] {
        let out = scratch_file("hls", name);
        let r = oxideav(&["remux", &input, out.to_str().unwrap()]);
        assert!(r.ok, "remux {input}: {}", r.stderr);
        let probe = oxideav(&["probe", out.to_str().unwrap()]);
        assert!(probe.ok, "{}", probe.stderr);
        assert!(probe.stdout.contains("codec=h264"), "{}", probe.stdout);
        assert!(probe.stdout.contains("codec=aac"), "{}", probe.stdout);
        outputs.push(std::fs::read(&out).unwrap());
    }
    assert!(outputs[0].len() > 10_000);
    assert!(outputs[0] == outputs[1], "clear and decrypted remux alike");
}

#[test]
fn hls_preferences_apply_before_a_variant_or_rendition_is_fetched() {
    let server = FixtureServer::start(fixtures());
    let master = std::fs::read_to_string(fixtures().join("fmp4/master.m3u8")).unwrap();
    let extra = "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"group_aud\",NAME=\"Japanese\",LANGUAGE=\"ja\",URI=\"ja.m3u8\"";
    let master = master.replacen(
        "#EXT-X-STREAM-INF",
        &format!("{extra}\n#EXT-X-STREAM-INF"),
        1,
    );
    server.set_versions("/plain/fmp4/localized.m3u8", vec![master.into_bytes()]);
    server.set_versions(
        "/plain/fmp4/ja.m3u8",
        vec![std::fs::read(fixtures().join("fmp4/audio.m3u8")).unwrap()],
    );
    let uri = server.url("/plain/fmp4/localized.m3u8");
    for (flag, value) in [
        ("--hls-variant", "0"),
        ("--hls-max-bandwidth", "12000"),
        ("--hls-max-resolution", "64x48"),
    ] {
        server.clear_seen();
        let r = oxideav(&[
            "probe",
            &uri,
            flag,
            value,
            "--hls-audio-language",
            "fr,ja-JP",
        ]);
        assert!(r.ok, "{flag}: {}", r.stderr);
        assert!(r.stdout.contains("video 64x48"), "{}", r.stdout);
        let paths: Vec<_> = server.seen().into_iter().map(|s| s.path).collect();
        assert!(paths.iter().any(|p| p.ends_with("/ja.m3u8")), "{paths:?}");
        assert!(
            !paths
                .iter()
                .any(|p| p.ends_with("/audio.m3u8") || p.contains("high")),
            "{paths:?}"
        );
    }
}

#[test]
fn completed_playlist_start_offset_is_opt_in() {
    let server = FixtureServer::start(fixtures());
    let playlist = std::fs::read_to_string(fixtures().join("ts/media.m3u8"))
        .unwrap()
        .replacen("#EXTINF:", "#EXT-X-START:TIME-OFFSET=-1.5\n#EXTINF:", 1);
    server.set_versions("/plain/ts/start.m3u8", vec![playlist.into_bytes()]);
    let uri = server.url("/plain/ts/start.m3u8");
    for (args, first) in [
        (vec!["probe", &uri[..]], "/plain/ts/s0.ts"),
        (
            vec!["--hls-honor-start", "probe", &uri[..]],
            "/plain/ts/s2.ts",
        ),
    ] {
        server.clear_seen();
        let r = oxideav(&args);
        assert!(r.ok, "{}", r.stderr);
        let requests: Vec<_> = server
            .seen()
            .into_iter()
            .map(|s| s.path)
            .filter(|path| path.ends_with(".ts"))
            .collect();
        assert!(requests.iter().any(|s| s == first), "{requests:?}");
        assert!(requests.iter().all(|s| s.as_str() >= first), "{requests:?}");
    }
}
