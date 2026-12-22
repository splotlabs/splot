# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Prepare verified Y4M inputs for the Auto experiment (ENC-PERF-HARNESS)."""

import argparse
from contextlib import ExitStack
import hashlib
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import urllib.request

MANIFEST = Path(__file__).resolve().parents[1] / "tests/perf/auto-v1.toml"
SPLITS = ("train", "validation", "final")


def catalog():
    with MANIFEST.open("rb") as stream:
        return tomllib.load(stream)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def frame_bytes(clip):
    width, height = clip["size"]
    return width * height * 3 // 2 * (2 if clip["format"] == "420p10" else 1)


def xiph(clip, count, path):
    width, height = clip["size"]
    fmt = " C420p10" if clip["format"] == "420p10" else ""
    header = f"YUV4MPEG2 W{width} H{height} F{clip['fps']}:1 Ip A1:1{fmt}\n"
    length = len(header) + count * (frame_bytes(clip) + 6)
    url = "https://media.xiph.org/video/derf/" + clip["source"]
    request = urllib.request.Request(url, headers={"Range": f"bytes=0-{length - 1}"})
    with urllib.request.urlopen(request, timeout=60) as response, path.open("wb") as output:
        if response.status != 206 or response.headers.get("Content-Length") != str(length):
            raise ValueError(f"Expected the first {length} bytes from {url}.")
        shutil.copyfileobj(response, output, length=1024 * 1024)


def ewouth(clip, count, path, avmdec, cache):
    name = clip["source"]
    fetch = Path(__file__).with_name("check-external-vectors.py")
    cache.mkdir(exist_ok=True)
    subprocess.run([sys.executable, fetch, "ewouth-av2", cache, "--fetch", name], check=True)
    subprocess.run([avmdec, "--threads=1", f"--limit={count}", "-o", path, cache / name], check=True)
    # A final temporal unit can yield more than one display frame.
    with path.open("r+b") as output:
        end = len(output.readline()) + count * (frame_bytes(clip) + 6)
        if path.stat().st_size < end:
            raise ValueError(f"AVM returned fewer than {count} frames for {name}.")
        output.truncate(end)


def read_frame(stream, length):
    if stream.readline() != b"FRAME\n" or len(data := stream.read(length)) != length:
        raise ValueError(f"Missing or incomplete frame in {stream.name}.")
    return data


def solid(width, height, y):
    return bytearray([y]) * (width * height) + bytes([128]) * (width * height // 2)


def subtitle(frame, width, height):
    # Three five-row glyphs. Half-intensity edges retain thin strokes.
    for row, bits in enumerate(("010101111", "101101001", "111101111", "101101100", "101010111")):
        for i in range(-4, 4):
            for col, bit in enumerate(bits):
                if bit == "1":
                    x = width // 2 + i * 36 + col * 3 + col // 3 * 2
                    p = (height - 32 + row * 2) * width + x
                    frame[p:p + 3] = bytes((128, 235, 128))
                    frame[p + width:p + width + 3] = bytes((128, 235, 128))


def desktop(screen, webcam, width, height, inset):
    out = bytearray()
    screen_offset = webcam_offset = 0
    for divisor in (1, 2, 2):
        w, h = width // divisor, height // divisor
        iw, ih = (v // divisor for v in inset)
        for y in range(h):
            start = screen_offset + (y // 2) * (w // 2)
            row = bytearray(w)
            row[::2] = row[1::2] = screen[start:start + w // 2]
            if y < ih:
                offset = webcam_offset + y * iw
                row[-iw:] = webcam[offset:offset + iw]
            out.extend(row)
        screen_offset += w * h // 4
        webcam_offset += iw * ih
    return out


def geometry(kind, width, height, t):
    image = solid(width, height, 16)
    for y in range(-height // 2, height // 2):
        for x in range(-width // 2, width // 2):
            u, v = x, y
            if kind == "pan":
                u += 2 * t
            elif kind == "zoom":
                u, v = x * 64 // (64 + t), y * 64 // (64 + t)
            elif x * x + y * y < 48 ** 2:
                # Rotation through 2 atan(t/64), with no floating-point rounding.
                c, s, d = 4096 - t * t, 128 * t, 4096 + t * t
                u, v = (c * x + s * y) // d + 83, (c * y - s * x) // d
            image[(height // 2 + y) * width + width // 2 + x] = 32 + ((u // 5 * 57 ^ v // 7 * 31) % 192)
    return image


def scene(kind, size, t, sources, inset=None):
    w, h = size
    if kind == "logo":
        image = solid(w, h, 16)
        for row in range(8):
            start = (h // 2 + row) * w + w // 2
            image[start:start + 8] = bytes((235, 64) if row % 2 else (64, 235)) * 4
        return image
    if kind in ("pan", "zoom", "rotation"):
        return geometry(kind, w, h, t)
    if kind == "cuts":
        if t < 8 or t == 20 or (24 <= t < 32 and t % 2):
            return solid(w, h, 235 if t == 20 else 16)
        image = bytearray(sources[0])
        if t < 16:
            scale = bytes(16 + (value - 16) * (t - 7) // 8 for value in range(256))
            image[:w * h] = image[:w * h].translate(scale)
        if t >= 32:
            subtitle(image, w, h)
        return image
    camera, screen, webcam = sources
    if t >= 40 or (t < 8 and kind == "camera"):
        return camera
    if t < 8 and kind == "slate":
        image = solid(w, h, 16)
        subtitle(image, w, h)
        return image
    if kind in ("slate", "camera", "screen"):
        return desktop(screen, webcam, w, h, inset)
    raise ValueError(f"Unknown scene {kind}.")


def generate(clip, count, path, clips, root):
    inputs = clip.get("inputs", [])
    inset = clips[inputs[-1]]["size"] if inputs else None
    w, h = clip["size"]
    with ExitStack() as stack, path.open("wb") as output:
        streams = []
        for name in inputs:
            stream = stack.enter_context((root / f"{name}.y4m").open("rb"))
            stream.readline()
            streams.append((stream, frame_bytes(clips[name])))
        output.write(f"YUV4MPEG2 W{w} H{h} F{clip['fps']}:1 Ip C420jpeg\n".encode())
        for t in range(count):
            sources = [read_frame(stream, size) for stream, size in streams]
            planes = scene(clip["recipe"], (w, h), t, sources, inset)
            output.write(b"FRAME\n")
            output.write(planes)


def prepare(manifest, split, root, avmdec, names):
    if split == "final" and manifest["limits"]["status"] != "approved":
        raise ValueError("The final split is sealed. Obtain approval of the limits first.")
    clips = manifest[split]
    count = manifest["frames"]
    root.mkdir(exist_ok=True, parents=True)
    done = set()

    def materialize(name):
        if name in done:
            return
        if name not in clips:
            raise ValueError(f"Input {name} is outside the {split} split.")
        clip = clips[name]
        dest = root / f"{name}.y4m"
        if dest.exists():
            if digest(dest) != clip["sha256"]:
                raise ValueError(f"The input hash differs for {dest}. Use a new directory.")
        else:
            with tempfile.TemporaryDirectory(dir=root) as temp:
                path = Path(temp) / dest.name
                if "recipe" in clip:
                    for source in clip.get("inputs", []):
                        materialize(source)
                    generate(clip, count, path, clips, root)
                elif clip["source"].endswith(".ivf"):
                    ewouth(clip, count, path, avmdec, root / "ivf")
                else:
                    xiph(clip, count, path)
                if digest(path) != clip["sha256"]:
                    raise ValueError(f"The input hash differs for {name}. Check the source and decoder revision.")
                dest.hardlink_to(path)
        done.add(name)
        print(f"{name} {clip['sha256']}", flush=True)

    for name in names or clips:
        materialize(name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--split", choices=SPLITS, default="train")
    parser.add_argument("--avmdec", default="avmdec")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--baseline", action="store_true")
    selection.add_argument("--id", action="append")
    args = parser.parse_args()
    manifest = catalog()
    try:
        prepare(manifest, args.split, args.directory, args.avmdec,
                manifest["baseline"] if args.baseline else args.id)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
