"""Run with python3 scripts/check_media.py /absolute/path/to/oxideav.

Needs ffmpeg with libx264 and libopus, and ffprobe. Uses generated media in
a fresh temporary directory. A nonzero exit reports a failed check.
"""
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
    print("PASS" if ok else "FAIL", label, "observed", actual, "expected", expected)
    if not ok:
        failures.append(label)


def run_job(dest, track, media="video", threads=1, expected=0):
    return oxide("run", "--threads", str(threads), "--inline",
                 json.dumps({dest: {media: [track]}}), expected=expected)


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
    leftovers = list(work.glob("*.oxideav-part"))
    check("no abandoned staging files", leftovers, [])


with tempfile.TemporaryDirectory(prefix="oxideav-media-check-") as temp:
    work = Path(temp)
    media_tests()
print(len(failures), "failed checks")
sys.exit(int(bool(failures)))
