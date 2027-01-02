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
    for (args, expected) in [
        (vec!["probe", &uri[..]], &["/plain/ts/s0.ts"][..]),
        (
            vec!["--hls-honor-start", "probe", &uri, "--hls-read-ahead", "4"],
            &["/plain/ts/s2.ts"][..],
        ),
        (
            vec![
                "probe",
                &uri,
                "--hls-honor-start",
                "--count-packets",
                "--hls-read-ahead",
                "0",
            ],
            &["/plain/ts/s2.ts", "/plain/ts/s3.ts"][..],
        ),
        (
            vec!["probe", &uri, "--count-packets", "--hls-read-ahead", "3"],
            &[
                "/plain/ts/s0.ts",
                "/plain/ts/s1.ts",
                "/plain/ts/s2.ts",
                "/plain/ts/s3.ts",
            ][..],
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
        assert_eq!(requests, expected, "{args:?}");
    }
}

#[test]
fn transcode_webvtt_from_media_playlist_or_selected_rendition() {
    let server = FixtureServer::start(fixtures());
    let master = "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"en\",DEFAULT=YES,AUTOSELECT=YES,LANGUAGE=\"en\",URI=\"unused.m3u8\"\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"de\",LANGUAGE=\"de\",URI=\"de.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=12000,SUBTITLES=\"s\",RESOLUTION=64x48\nlow.m3u8\n";
    let playlist =
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.vtt\n#EXTINF:2,\nb.vtt\n#EXT-X-ENDLIST\n";
    let held = "00:01.250 --> 00:02.500\nGuten Tag\n\n";
    let head = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:9000,LOCAL:00:00.000\n\n";
    for (name, body) in [
        ("subs.m3u8", master.to_owned()),
        ("de.m3u8", playlist.to_owned()),
        ("a.vtt", format!("{head}{held}")),
        (
            "b.vtt",
            format!("{head}{held}00:02.600 --> 00:03.100\nEnde\n"),
        ),
    ] {
        server.set_versions(&format!("/plain/fmp4/{name}"), vec![body.into_bytes()]);
    }
    let master = server.url("/plain/fmp4/subs.m3u8");
    let vtt = server.url("/plain/fmp4/de.m3u8");
    let args = ["--hls-subtitle-language", "de-CH,en"];
    let probe = oxideav(&["probe", &master, args[0], args[1]]);
    assert!(
        probe.ok && probe.stdout.contains("[Subtitle]  codec=webvtt"),
        "{} {}",
        probe.stderr,
        probe.stdout
    );
    for (input, name) in [(&vtt, "direct.srt"), (&master, "selected.srt")] {
        let out = scratch_file("hls", name);
        let r = oxideav(&[
            "--no-hwaccel",
            args[0],
            args[1],
            "transcode",
            input,
            out.to_str().unwrap(),
            "--codec-subtitle",
            "subrip",
        ]);
        assert!(r.ok, "{name}: {}", r.stderr);
        let contents = std::fs::read_to_string(&out).unwrap();
        assert_eq!(contents.matches("Guten Tag").count(), 1, "{contents}");
        assert!(
            contents.contains("00:00:01,350 --> 00:00:02,600"),
            "{contents}"
        );
        assert!(
            contents.contains("00:00:02,700 --> 00:00:03,200"),
            "{contents}"
        );
    }
    assert!(
        !server
            .seen()
            .iter()
            .any(|s| s.path.ends_with("unused.m3u8"))
    );
}

#[cfg(feature = "convert")]
#[test]
fn convert_subtitles_and_copy_mapped_cues() {
    let vtt = scratch_file("hls", "local.vtt");
    let srt = vtt.with_extension("srt");
    let back = vtt.with_file_name("back.vtt");
    let playlist = vtt.with_extension("m3u8");
    let copy = vtt.with_file_name("copy.vtt");
    std::fs::write(&vtt, "WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00.000,MPEGTS:45000\n\nfirst-id\n00:01.750 --> 00:03.500 vertical:rl region:bottom\nExample\n\n").unwrap();
    std::fs::write(
        &playlist,
        format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n{}\n#EXT-X-ENDLIST\n",
            vtt.file_name().unwrap().to_str().unwrap()
        ),
    )
    .unwrap();
    for (cmd, input, out, timing) in [
        ("convert", &vtt, &srt, "00:00:01,750 --> 00:00:03,500"),
        ("convert", &srt, &back, "00:00:01.750 --> 00:00:03.500"),
        (
            "transcode",
            &playlist,
            &srt,
            "00:00:02,250 --> 00:00:04,000",
        ),
        (
            "remux",
            &playlist,
            &copy,
            "first-id\n00:00:02.250 --> 00:00:04.000 vertical:rl region:bottom",
        ),
    ] {
        let r = oxideav(&[
            "--no-hwaccel",
            cmd,
            input.to_str().unwrap(),
            out.to_str().unwrap(),
        ]);
        assert!(r.ok, "{cmd} {out:?}: {}", r.stderr);
        let contents = std::fs::read_to_string(out).unwrap();
        assert!(
            contents.contains(timing) && contents.contains("Example"),
            "{cmd} {out:?}: {contents}"
        );
    }
}

#[test]
fn probe_json_counts_hls_media_without_using_playlist_size() {
    let path = local("fmp4/master.m3u8");
    let r = oxideav(&["probe", "--json", "--count-packets", &path]);
    assert!(r.ok, "{}", r.stderr);
    let doc: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(doc["format"], "hls");
    assert_eq!(doc["duration_us"], 4_000_000);
    for key in ["size_bytes", "bit_rate", "demux_error"] {
        assert_eq!(doc.get(key), Some(&serde_json::Value::Null));
    }
    let streams = doc["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    for s in streams {
        assert!(s["packets"]["count"].as_u64().unwrap() > 0);
        assert!(s["packets"]["size_bytes"].as_u64().unwrap() > 0);
    }
}

#[test]
fn packet_budget_spans_tracks_and_avoids_unused_segments() {
    let server = FixtureServer::start(fixtures());
    let uri = server.url("/plain/ts/media.m3u8");
    let r = oxideav(&["probe", &uri, "--json", "--max-packets", "3"]);
    assert!(r.ok, "{}", r.stderr);
    let doc: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(doc["scan"]["stop_reason"], "limit");
    let streams = doc["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    let total: u64 = streams
        .iter()
        .map(|s| s["packets"]["count"].as_u64().unwrap())
        .sum();
    assert_eq!(total, 3);
    let segments: Vec<_> = server
        .seen()
        .into_iter()
        .map(|r| r.path)
        .filter(|p| p.ends_with(".ts"))
        .collect();
    assert_eq!(segments, ["/plain/ts/s0.ts"]);
}
