# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Immutable inputs of the #3215 historical checks, calibration and RedKayak control."""

import hashlib
import json
import struct
import tempfile
from dataclasses import dataclass
from fractions import Fraction
from pathlib import Path

import campaign
import measure


@dataclass(frozen=True)
class Source:
    name: str
    sha: str
    width: int
    height: int
    fps: str
    depth: int
    frames: int = 130
    raw_sha: str = ""
    prefixes: tuple[tuple[int, str], ...] = ()
    records: int = 0


# #3136 comment 8132330222 provides the raw Y4M hashes. The stream and full raw-plane
# hashes are from tests/conformance/ewouth-av2.toml at abf4940d3. Prefixes use the exact
# Y4M bytes from that stock decoder after validating every plane of the full stream.
SOURCES = {
    "SceneComposition": Source(
        "SceneComposition_1.y4m",
        "efc83d8702488a7d5b8c1cc9262c175becbc9f65e1256a2d0022141f16bb61c3",
        1920,
        1080,
        "15",
        8,
    ),
    "Wikipedia": Source(
        "Wikipedia_1920x1080p30.y4m",
        "2fd9ac850d5d71f6274e7b8ae5828c3f949210874048f644fc91153bdae87c07",
        1920,
        1080,
        "30",
        8,
    ),
    "Johnny": Source(
        "Johnny_1280x720_60_qp135_600f.ivf",
        "0ff30740fc9e9f2d51b60391b793e03473abe71d2736c4aaead4227514c4a701",
        1280,
        720,
        "60",
        8,
        600,
        "61dd8954215544cd7204eab02ce024c7e6153e31cd0255cfb3e087a4ded2a21e",
        ((180, "2d255865a4283ae83516032f5802baa1acd708a78d71e567430b5e09193f6c5d"),),
        318,
    ),
    "DrivingPOV": Source(
        "Netflix_DrivingPOV_720p_60fps_10bit_420_qp160_209f.ivf",
        "956ef5e69b096567d772b67dd2979693fdaa95d65fb470bb3780f3f162eb2c9d",
        1280,
        720,
        "60000/1001",
        10,
        209,
        "48855c3ab5ec7f0ad64b5f442034535c25079e275ed3447c4bdf186727e552f4",
        (
            (33, "de0acf5261e6ed99e70dcd100a4813486bd0e7632b334301523485fcf9c05afa"),
            (200, "319e25e0e9455bd39d9cb4b4aa7ab3cb410f750382b18e2abcbe1a6f4f43f025"),
        ),
        131,
    ),
    "Scroll": Source(
        "scroll3094.y4m",
        "42e7fa1eb9336a0c6e919ee0cdedc1209c2d2885c8981929f0ff6c66c0b2cc44",
        320,
        240,
        "30",
        8,
        96,
    ),
    "ParkJoy": Source(
        "ParkJoy_480x270_50.y4m",
        "61bcf5d853f548bfdf75e5925582b9ef95ad1e60e9792bf4e0bb275c024d3826",
        480,
        270,
        "50",
        8,
    ),
    "SparksElevator": Source(
        "SparksElevator_480x270p_5994_10bit.y4m",
        "f40e8b7b3ee6597a2ec7e9d71a67255da6ec4e1f7864ed5ab0c1dcb539c366d7",
        480,
        270,
        "60000/1001",
        10,
    ),
    "RedKayak": Source(
        "RedKayak_360_2997.y4m",
        "01f2123abceaff05e2cf4ff945db331bce36d8f787e213d67094f37a2f5b2ac9",
        640,
        360,
        "30000/1001",
        8,
    ),
}


def scroll():
    """Splot's screen_still_and_scroll_vbr_and_cbr_match_crf at the frozen revision."""
    yield b"YUV4MPEG2 W320 H240 F30:1 Ip A0:0 C420jpeg\n"
    page = bytearray()
    for y in range(240 + (95 - 48) * 6):
        row = y // 12
        for x in range(320):
            glyph = ((x // 7 * 37 + row * 101 + 1) * 2654435761) & 0xFFFF_FFFF
            dot = (glyph >> (4 + ((y % 12 // 2) * 3 + (x % 7 // 2) * 2) % 24)) & 3
            bg = 226 if row % 2 else 236
            page.append((bg, 24, 72, 136)[dot] if y % 12 < 9 and x % 7 < 5 else bg)
    chroma = bytes([128]) * (320 * 240 // 2)
    for i in range(96):
        offset = max(0, i - 48) * 6 * 320
        yield b"FRAME\n"
        yield page[offset : offset + 320 * 240]
        yield chroma


def verify_scroll():
    h = hashlib.sha256()
    for chunk in scroll():
        h.update(chunk)
    if h.hexdigest() != SOURCES["Scroll"].sha:
        raise ValueError("the #3094 generator changed")


def validate_y4m(path, src, count, raw=False):
    data = campaign.y4m(path, raw=raw)
    if any(data[k] != getattr(src, k) for k in ("width", "height", "depth", "fps")):
        raise ValueError(f"{path.name} has the wrong geometry, depth or cadence")
    if data["frames"] != count:
        raise ValueError(f"{path.name} expected {count} displays, found {data['frames']}")
    if raw and data["raw_sha256"] != src.raw_sha:
        raise ValueError(f"{path.name} decoded planes disagree with EwoutH AVM hash")


def input_records(path, src):
    """EwoutH inputs may count displays in the header and pack multiple displays per record."""
    size = path.stat().st_size
    if size < 32:
        raise ValueError("truncated source IVF header")
    with path.open("rb") as f:
        sig, version, offset, tag, w, h, num, den, declared, _ = struct.unpack(
            "<4sHH4sHHIIII", f.read(32)
        )
        if (sig, version, tag, w, h) != (b"DKIF", 0, b"AV02", src.width, src.height):
            raise ValueError("incorrect source IVF header")
        if not 32 <= offset <= size or not den or Fraction(num, den) != Fraction(src.fps):
            raise ValueError("incorrect source cadence or header length")
        f.seek(offset)
        count = 0
        while f.tell() < size:
            if size - f.tell() < 12:
                raise ValueError("truncated source IVF record")
            length, _ = struct.unpack("<IQ", f.read(12))
            if not 0 < length <= size - f.tell():
                raise ValueError("bad source IVF record")
            f.seek(length, 1)
            count += 1
        if declared not in (0, count, src.frames) or count != src.records:
            raise ValueError("incorrect number of source records")
    return {"records": count, "declared": declared, "displays": src.frames}


def prefix(full, target, src, n):
    size = src.width * src.height * 3 // 2 * (2 if src.depth == 10 else 1)
    with full.open("rb") as f, target.open("xb") as out:
        out.write(f.readline(4096))
        for _ in range(n):
            line = f.readline(4096)
            if not line.endswith(b"\n") or line.split()[:1] != [b"FRAME"]:
                raise ValueError("invalid prefix boundary")
            body = f.read(size)
            if len(body) != size:
                raise ValueError("truncated source planes")
            out.write(line)
            out.write(body)
    validate_y4m(target, src, n)
    return measure.digest(target)


def identity(src, stock_hash):
    return {"source_sha256": src.sha, "raw_sha256": src.raw_sha, "decoder_sha256": stock_hash}


def materialize(cache, src, path, stock, stock_hash):
    cache.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=cache.parent) as tmp:
        work = Path(tmp)
        if src.raw_sha:
            full = work / "full.y4m"
            campaign.run(
                [
                    stock,
                    "decode",
                    str(path),
                    "--threads",
                    "1",
                    "--output-format",
                    "y4m",
                    "-o",
                    str(full),
                ],
                work,
                "decode",
                3600,
            )
            validate_y4m(full, src, src.frames, raw=True)
            hashes = {str(n): prefix(full, work / f"{n}.y4m", src, n) for n, _ in src.prefixes}
            if hashes != {str(n): sha for n, sha in src.prefixes}:
                raise ValueError(f"{src.name} staged bytes differ from the frozen prefixes")
            full.unlink()
            campaign.write_json(
                work / "source.json", dict(identity(src, stock_hash), hashes=hashes)
            )
        else:
            with (work / src.name).open("xb") as f:
                f.writelines(scroll())
            measure.verify_input(work / src.name, src.sha)
        work.rename(cache)


def inspect(title, options, stock, stock_hash, prepare=False):
    src = SOURCES[title]
    cache = options.root / "_inputs" / title
    if cache.resolve() != cache:
        raise ValueError("input cache cannot redirect to a different directory")
    path = (options.stock if src.raw_sha else options.inputs) / src.name
    status = {"source": src.name, "sha256": src.sha, "status": "exact", "ready": True}
    if title == "Scroll":
        verify_scroll()
        path = cache / src.name
        status["kind"] = "registered-generator"
    else:
        measure.verify_input(path, src.sha)
        status["kind"] = "EwoutH" if src.raw_sha else "raw-3136"
    if src.raw_sha:
        status.update(input_records(path, src), oracle_raw_sha256=src.raw_sha)
    if title == "Scroll" or src.raw_sha:
        if prepare and not cache.exists():
            materialize(cache, src, path, stock, stock_hash)
        if not cache.exists():
            return dict(status, ready=False), {}
    if src.raw_sha:
        meta = json.loads((cache / "source.json").read_text())
        if meta.get("hashes") != {str(n): sha for n, sha in src.prefixes} or any(
            meta.get(k) != v for k, v in identity(src, stock_hash).items()
        ):
            raise ValueError(f"{title} cache has different source or decoder")
        files = {n: (cache / f"{n}.y4m", sha) for n, sha in src.prefixes}
        status["prefixes"] = meta["hashes"]
    else:
        files = {src.frames: (path, src.sha)}
    for n, (file, sha) in files.items():
        if src.raw_sha or title == "Scroll":
            measure.verify_input(file, sha)
        validate_y4m(file, src, n)
    return status, files
