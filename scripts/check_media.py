"""Run with python3 scripts/check_media.py /absolute/path/to/oxideav.

Needs FFmpeg 6+ with libx264 and libopus, and ffprobe. Generates media in
a temporary directory and checks presentation and decode timelines, remux
fidelity, speaker order, sample counts and file safety. For random access,
also run cargo test --locked -p oxideav-cli --test media_seek.
"""
from fractions import Fraction
import json
import math
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import wave

if len(sys.argv) != 2:
    raise SystemExit(__doc__)
cli = str(Path(shutil.which(sys.argv[1]) or sys.argv[1]).resolve())
failures = []


def process(*args, expected=0):
    p = subprocess.run(args, cwd=work, capture_output=True, timeout=60)
    if p.returncode != expected:
        raise RuntimeError(f"{args} exited {p.returncode}. {p.stderr.decode(errors='replace')[:500]}")
    return p.stdout


def oxide(*args, expected=0):
    return process(cli, "--no-hwaccel", *args, expected=expected)


def make(*args):
    process("ffmpeg", "-v", "error", "-nostdin", *args)


def measure(path):
    return json.loads(process("ffprobe", "-v", "error", "-count_frames", "-show_streams",
                              "-of", "json", path))["streams"]


def check(label, actual, expected):
    ok = math.isclose(actual, expected, abs_tol=0.001) if isinstance(expected, float) else actual == expected
    if ok:
        print("PASS", label)
    else:
        print("FAIL", label, "observed", actual, "expected", expected)
        failures.append(label)


def run_job(dest, track, media="video", threads=1, expected=0):
    return oxide("run", "--threads", str(threads), "--inline",
                 json.dumps({dest: {media: [track]}}), expected=expected)


def packet_clock(path, stream="v:0"):
    """Read exact timestamps as rational seconds, including negative DTS."""
    probe = json.loads(process(
        "ffprobe", "-v", "error", "-select_streams", stream,
        "-show_entries", "stream=time_base:packet=pts,dts,flags", "-of", "json", path))
    base = Fraction(probe["streams"][0]["time_base"])
    return [(p["pts"] * base, p.get("dts") * base if "dts" in p else None,
             "K" in p["flags"]) for p in probe["packets"]]


def decode(path, *args):
    return process("ffmpeg", "-nostdin", "-v", "error", "-xerror", "-i", path,
                   "-threads", "1", *args, "-")


def timeline_tests():
    # Force two presentation gaps and reorder the source into B pictures.
    # A duration or frame count alone misses a constant offset or a gap
    # that was flattened and then added to the tail of the movie.
    src = "timeline.mp4"
    make("-f", "lavfi", "-i", "testsrc2=size=64x48:rate=10",
         "-vf", "setpts=PTS+gte(N\\,3)+2*gte(N\\,6)", "-fps_mode", "vfr",
         "-frames:v", "10", "-c:v", "libx264", "-threads", "1",
         "-g", "5", "-sc_threshold", "0", "-bf", "2", "-b_strategy", "0", src)
    expected = [Fraction(i, 10) for i in (0, 1, 2, 4, 5, 6, 9, 10, 11, 12)]
    original = packet_clock(src)
    check("input has B-picture reordering", [p[0] for p in original] != expected, True)
    check("input presentation times", sorted(p[0] for p in original), expected)
    raw = decode(src, "-map", "0:v", "-fps_mode", "passthrough", "-f", "rawvideo")
    for dest in ("copy.mp4", "copy.mov", "copy.mkv"):
        oxide("remux", src, dest)
        observed = packet_clock(dest)
        # Matroska stores presentation time. The decoder derives DTS
        # and may leave the initial decode timestamps unspecified.
        if dest.endswith(".mkv"):
            check(dest + " PTS and sync flags",
                  [(p, key) for p, _, key in observed],
                  [(p, key) for p, _, key in original])
        else:
            check(dest + " PTS, DTS and sync flags", observed, original)
        decoded = decode(dest, "-map", "0:v", "-fps_mode", "passthrough", "-f", "rawvideo")
        check(dest + " all decoded pixels", decoded == raw, True)

    for dest, codec, extra in (
            ("reorder.mp4", "h264", ["-o", "bframes=2", "-o", "gop=5"]),
            ("part2.avi", "mpeg4video", []),
            ("photo.avi", "mjpeg", ["-o", "quality=81"]),
            ("lossless.mkv", "ffv1", []),
            ("vp9.webm", "vp9", [])):
        oxide("transcode", src, dest, "--codec-video", codec, *extra)
        packets = packet_clock(dest)
        check(dest + " PTS", sorted(p[0] for p in packets), expected)
        dts = [d for _, d, _ in packets]
        check(dest + " DTS strictly increasing",
              all(a < b for a, b in zip(dts, dts[1:])), True)
        check(dest + " pictures decoded", int(measure(dest)[0]["nb_read_frames"]), len(expected))
        if dest == "reorder.mp4":
            check(dest + " decode lead", dts, [Fraction(-1, 10), *expected[:-1]])
            check(dest + " reordered pictures", [p[0] for p in packets] != expected, True)
            check(dest + " duration", float(measure(dest)[0]["duration"]), 1.3)


def surround_tests():
    # Different deterministic values in each channel and sample. The last
    # block is partial, and high amplitudes exercise signed PCM end points.
    for channels, layout in [(6, "5.1"), (8, "7.1")]:
        src = f"input-{channels}.wav"
        samples = 12_345
        pcm = b"".join(struct.pack("<H", (i * (1 + 13 * c) + c * 2701) % 65536)
                       for i in range(samples) for c in range(channels))
        (work / "interleaved.raw").write_bytes(pcm)
        make("-f", "s16le", "-ar", "48000", "-ac", str(channels), "-channel_layout", layout,
             "-i", "interleaved.raw", "-c:a", "pcm_s16le", src)
        for ext, codec in (("wav", "pcm_s24le"), ("mov", "pcm_s16le"),
                           ("flac", "flac"), ("mka", "flac")):
            dest = f"surround-{channels}.{ext}"
            oxide("transcode", src, dest, "--codec-audio", codec)
            stream = measure(dest)[0]
            check(dest + " audio shape", (stream["codec_name"], stream["channels"],
                                          int(stream["sample_rate"])), (codec, channels, 48000))
            # Requiring a specific output speaker layout catches mislabeled
            # rear and side pairs even if the underlying bytes are unchanged.
            normalized = decode(dest, "-map", "0:a", "-channel_layout", layout, "-f", "s16le")
            check(dest + " speaker order and every sample", normalized == pcm, True)
            if ext in ("mov", "wav"):
                check(dest + " channel layout", stream.get("channel_layout"), layout)
            back = f"{dest}-decoded.wav"
            oxide("transcode", dest, back, "--codec-audio", "pcm_s16le")
            check(back + " lossless round trip",
                  decode(back, "-map", "0:a", "-channel_layout", layout, "-f", "s16le") == pcm, True)

    # Interleaving a short surround track with a longer reordered video
    # exercises two independent stream time bases and an early audio EOF.
    make("-i", "timeline.mp4", "-i", "input-6.wav", "-map", "0:v", "-map", "1:a",
         "-c:v", "copy", "-c:a", "flac", "mixed.mkv")
    oxide("remux", "mixed.mkv", "mixed-copy.mkv")
    for stream in ("v:0", "a:0"):
        check(f"mixed track {stream} packet timeline",
              packet_clock("mixed-copy.mkv", stream), packet_clock("mixed.mkv", stream))
    check("mixed FLAC audio payload", decode("mixed-copy.mkv", "-map", "0:a", "-f", "s16le") ==
          decode("input-6.wav", "-f", "s16le"), True)


def media_tests():
    make("-f", "lavfi", "-i", "testsrc2=size=64x48:rate=10", "-frames:v", "20",
         "-c:v", "libx264", "-threads", "1", "-pix_fmt", "yuv420p", "-bf", "2", "-g", "50", "input.mp4")
    make("-f", "lavfi", "-i", "testsrc2=size=64x48:rate=10", "-frames:v", "1", "-threads", "1", "input.png")
    make("-f", "lavfi", "-i", "sine=d=1:r=48000", "-c:a", "pcm_s16le", "-ac", "2", "original.wav")
    make("-i", "original.wav", "-c:a", "libopus", "ref.opus")
    src = measure("input.mp4")[0]
    check("input frames", int(src["nb_read_frames"]), 20)
    check("input duration in seconds", float(src["duration"]), 2.0)
    for threads in (1, 2):
        path = work / f"existing{threads}.unknown"
        path.write_bytes(b"original")
        run_job(path.name, {"from": "original.wav"}, "audio", threads, expected=5)
        check(f"preexisting output intact with {threads} thread(s)", path.exists() and path.read_bytes() == b"original", True)
        original = (work / "original.wav").read_bytes()
        run_job("original.wav", {"from": "original.wav"}, "audio", threads, expected=3)
        check(f"same-file input preserved with {threads} thread(s)",
              (work / "original.wav").read_bytes() == original, True)
    for command, src_name in [("remux", "original.wav"), ("transcode", "original.wav"),
                              ("convert", "input.png")]:
        before = (work / src_name).read_bytes()
        oxide(command, src_name, src_name, expected=3)
        check(f"{command} same-file input preserved", (work / src_name).read_bytes() == before, True)
    for dest, options in (("a.avi", []), ("b.avi", ["-o", "quality=85"])):
        oxide("transcode", "input.mp4", dest, "--codec-video", "mjpeg", *options)
        video = measure(dest)[0]
        check(f"{dest} decoded frames", int(video["nb_read_frames"]), 20)
        check(f"{dest} duration in seconds", float(video["duration"]), 2.0)
    make("-f", "lavfi", "-i", "testsrc2=size=64x48:rate=10", "-frames:v", "8",
         "-c:v", "mpeg2video", "-bf", "2", "-threads", "1", "short.mkv")
    oxide("transcode", "short.mkv", "short.avi", "--codec-video", "mjpeg", "-o", "quality=85")
    check("drain delayed MPEG-2 frames", int(measure("short.avi")[0]["nb_read_frames"]), 8)
    for label, rate, timing, frames, seconds in (
            ("fractional", "30000/1001", [], 10, 1001 / 3000),
            ("variable", "10", ["-vf", "setpts=PTS+gte(N\\,3)", "-fps_mode", "vfr"], 8, 0.9)):
        src = label + ".mp4"
        dst = label + ".avifs"
        make("-f", "lavfi", "-i", f"testsrc2=size=64x48:rate={rate}", *timing,
             "-frames:v", str(frames), "-c:v", "libx264", "-bf", "0", "-threads", "1", src)
        check(label + " input duration", float(measure(src)[0]["duration"]), seconds)
        oxide("convert", src, "--opt", "codec=av1", dst)
        timed = max(measure(dst), key=lambda s: int(s.get("nb_read_frames", 0)))
        check(label + " sequence frames", int(timed["nb_read_frames"]), frames)
        check(label + " sequence duration", float(timed["duration"]), seconds)
    oxide("transcode", "input.mp4", "output.mp4", "--codec-video", "h264")
    check("AVCC MP4 decoded frames", int(measure("output.mp4")[0]["nb_read_frames"]), 20)
    for q in (1, 100):
        run_job(f"q{q}.jpg", {"from": "input.png", "codec": "mjpeg", "codec_params": {"quality": q}})
    check("JPEG quality options change output", (work / "q1.jpg").read_bytes() != (work / "q100.jpg").read_bytes(), True)
    run_job("job.avif", {"from": "input.png", "codec": "heif", "codec_params": {"codec": "av1"}})
    check("AV1 job major brand", (work / "job.avif").read_bytes()[8:12], b"avif")
    oxide("transcode", "input.mp4", "transcode.avifs", "--codec-video", "heif")
    check("AVIF sequence major brand", (work / "transcode.avifs").read_bytes()[8:12], b"avis")
    oxide("convert", "input.mp4", "convert.avifs")
    track = max(measure("convert.avifs"), key=lambda s: int(s.get("nb_read_frames", 0)))
    check("AVIF sequence track codec", track["codec_name"], "av1")
    check("AVIF sequence decoded frames", int(track["nb_read_frames"]), 20)
    check("AVIF sequence duration in seconds", float(track["duration"]), 2.0)
    oxide("transcode", "ref.opus", "back.wav", "--codec-audio", "pcm_s16le")
    with wave.open(str(work / "back.wav"), "rb") as f:
        check("Ogg Opus end trimming, PCM samples per channel", f.getnframes(), 48000)
    oxide("transcode", "original.wav", "ours.opus", "--codec-audio", "opus")
    data = (work / "ours.opus").read_bytes()
    skip = struct.unpack_from("<H", data, data.index(b"OpusHead") + 10)[0]
    offset = 0
    while offset < len(data):
        if data[offset:offset + 4] != b"OggS":
            raise RuntimeError("Invalid Ogg page signature")
        granule = struct.unpack_from("<q", data, offset + 6)[0]
        count = data[offset + 26]
        offset += 27 + count + sum(data[offset + 27:offset + 27 + count])
    check("last Opus granule minus pre-skip", granule - skip, 48000)
    oxide("remux", "ref.opus", "remux.opus")
    oxide("transcode", "remux.opus", "remux.wav", "--codec-audio", "pcm_s16le")
    with wave.open(str(work / "remux.wav"), "rb") as f:
        check("remux preserves Ogg Opus trim", f.getnframes(), 48000)
    for samples in (960, 1234, 48000, 48123):
        with wave.open(str(work / "source.wav"), "wb") as f:
            f.setparams((2, 2, 48000, 0, "NONE", ""))
            f.writeframes(bytes(samples * 4))
        oxide("transcode", "source.wav", "roundtrip.opus", "--codec-audio", "opus")
        oxide("transcode", "roundtrip.opus", "roundtrip.wav", "--codec-audio", "pcm_s16le")
        with wave.open(str(work / "roundtrip.wav"), "rb") as f:
            check(f"Opus {samples} samples round trip", f.getnframes(), samples)
    timeline_tests()
    surround_tests()
    leftovers = list(work.glob("*.oxideav-part"))
    check("no abandoned staging files", leftovers, [])


with tempfile.TemporaryDirectory(prefix="oxideav-media-check-") as temp:
    work = Path(temp)
    media_tests()
print(len(failures), "failed checks")
sys.exit(int(bool(failures)))
