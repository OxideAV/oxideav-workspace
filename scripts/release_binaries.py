"""Stage, run and package both Cargo binaries on the release runner."""

import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import wave
import zipfile


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def verify_binary(path, label):
    if label.startswith("windows-"):
        with path.open("rb") as exe:
            exe.seek(0x3C)
            exe.seek(struct.unpack("<I", exe.read(4))[0])
            signature, machine = struct.unpack("<4sH", exe.read(6))
        expected = 0xAA64 if label == "windows-arm64" else 0x8664
        require(signature == b"PE\0\0" and machine == expected, f"Wrong PE machine in {path}")
    elif label.endswith("-fullrust"):
        headers = subprocess.check_output(["readelf", "-lWd", path], text=True)
        require(not re.search(r"\b(INTERP|DYNAMIC|NEEDED)\b", headers), f"Dynamic ELF: {path}")
        with path.open("rb") as elf:
            elf.seek(18)
            machine = struct.unpack("<H", elf.read(2))[0]
        require(machine == (183 if "arm64" in label else 62), f"Wrong ELF machine in {path}")


def smoke(cli, player, work, fullrust, tag):
    runner = [os.environ["RUNNER_QEMU"]] if os.getenv("RUNNER_QEMU") else []

    def run(*args, success=True):
        result = subprocess.run(
            [*runner, *args], cwd=work, capture_output=True, timeout=120,
            env={**os.environ, "COLUMNS": "10", "LINES": "6"},
        )
        if (result.returncode == 0) != success:
            sys.stderr.buffer.write(result.stderr)
            raise SystemExit(f"{args} exited with {result.returncode}")
        return result

    for binary in (cli, player):
        version = run(binary, "--version").stdout.decode().strip()
        print(version, flush=True)
        if tag:
            require(version == f"{binary.stem} {tag[1:]}", f"Version mismatch for {tag}")

    pixels = b"P6\n2 1\n255\n\xff\x00\x00\x00\xff\x00"
    source = work / "source.ppm"
    source.write_bytes(pixels)
    run(cli, "--no-hwaccel", "convert", "source.ppm", "image.png")
    run(cli, "--no-hwaccel", "convert", "image.png", "roundtrip.ppm")
    require((work / "roundtrip.ppm").read_bytes() == pixels, "Image round trip changed pixels")
    if fullrust:
        os.link(source, work / "alias.ppm")
        run(cli, "convert", "source.ppm", "alias.ppm", success=False)
        require(source.samefile(work / "alias.ppm") and source.read_bytes() == pixels, "Input overwritten")
        ansi = run(player, "--vo", "ansi", "--ao", "none", "image.png").stdout
        require(b"38;2;255;0;0m" in ansi and b"38;2;0;255;0m" in ansi, "No terminal video")

    with wave.open(str(work / "audio.wav"), "wb") as audio:
        audio.setparams((1, 2, 8000, 0, "NONE", ""))
        audio.writeframes(b"\x01\x00\x00\xff" * 400)
    decoded = run(player, "--no-hwaccel", "--vo", "hash", "--ao", "hash", "audio.wav")
    require(b"hash:ao: 8db165122172c053  (800 samples per channel)" in decoded.stderr,
            f"Unexpected WAV playback: {decoded.stderr!r}")
    print("PNG round trip and WAV playback passed")


def package(label, targets):
    tag = os.getenv("RELEASE_TAG", "")
    require(not tag or re.fullmatch(r"v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?", tag), "Invalid release tag")
    version = tag or "preview-" + os.environ["GITHUB_SHA"][:12]
    name = f"oxideav-{version}-{label}"
    windows = label.startswith("windows-")
    target_dir = Path(os.getenv("CARGO_TARGET_DIR", "target"))
    output = Path("dist")
    output.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp).resolve() / name
        stage.mkdir()
        for doc in ("README.md", "LICENSE"):
            shutil.copy2(doc, stage)
        binaries = []
        for tool in ("oxideav", "oxideplay"):
            binary = stage / (tool + ".exe" if windows else tool)
            paths = [target_dir / arch / "dist" / binary.name for arch in targets.split(",")]
            if label == "macos-universal":
                subprocess.run(["lipo", "-create", *paths, "-output", binary], check=True)
                subprocess.run(["lipo", binary, "-verify_arch", "x86_64", "arm64"], check=True)
                subprocess.run(["codesign", "--force", "--sign", "-", binary], check=True)
                subprocess.run(["codesign", "--verify", "--all-architectures", binary], check=True)
            else:
                shutil.copy2(paths[0], binary)
            verify_binary(binary, label)
            binaries.append(binary)
        smoke(*binaries, Path(tmp), label.endswith("-fullrust"), tag)
        if windows:
            with zipfile.ZipFile(output / f"{name}.zip", "w", zipfile.ZIP_DEFLATED) as archive:
                for path in sorted(stage.iterdir()):
                    archive.write(path, f"{name}/{path.name}")
        else:
            with tarfile.open(output / f"{name}.tar.gz", "w:gz") as archive:
                archive.add(stage, arcname=name)


if __name__ == "__main__":
    if sys.argv[1:] == ["--smoke-only"]:
        directory = Path(os.getenv("CARGO_TARGET_DIR", "target")).resolve() / "debug"
        extension = ".exe" if os.name == "nt" else ""
        with tempfile.TemporaryDirectory() as tmp:
            smoke(directory / ("oxideav" + extension), directory / ("oxideplay" + extension),
                  Path(tmp), fullrust=False, tag="")
    else:
        package(*sys.argv[1:])
