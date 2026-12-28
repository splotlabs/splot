# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Deterministic integer SDR 4:2:0 inputs. No external images, glyphs or raw samples."""

import argparse
from fractions import Fraction
from pathlib import Path

import numpy as np

from campaign import write_json, y4m
from measure import digest, split_check

CALIBRATION = ("pan", "fade", "dark-grain", "still-scroll")
VALIDATION = ("flash-cut", "thin-text", "animation", "mixed-ui")


def pattern(kind, t, x, y, depth):
    shift = depth - 8
    scale = 1 << shift

    def noise(a, b, c, amplitude):
        v = (a * 32771 + b * 99991 + c * 287933 + 271828183) & 0xFFFFFFFF
        v = ((v ^ (v >> 16)) * 2246822519) & 0xFFFFFFFF
        v = ((v ^ (v >> 13)) * 3266489917) & 0xFFFFFFFF
        return (v ^ (v >> 16)) % (amplitude * 2 + 1) - amplitude

    def landscape(dx, dy, seed):
        a, b = x + dx, y + dy
        bank = b - 54 + (a % 52 - 26) ** 2 // 65 + noise(a // 9, b // 6, seed, 4)
        luma = np.where(
            bank < 0,
            198 - b // 2 + abs(a % 85 - 40) // 2,
            94 + bank // 3 + noise(a // 7, b // 4, seed, 38) + noise(a, b, seed, 19),
        )
        return luma, np.where(bank < 0, 160, 103) - a % 11, np.where(bank < 0, 105, 141) - b % 13

    def screen(dx, dy, seed):
        a, b = x + dx, y + dy
        col, row = a // 7, b // 11
        side, top = a % 7, b % 11
        code = (13 * row + 37 * col + seed) % 29
        ink = (
            (side == 1)
            | (top == 1)
            | ((side == 5) & (code % 2 == 0))
            | ((top == 4) & (code % 3 == 0))
            | ((top == 8) & (code % 4 == 0))
        )
        ink &= (top >= 1) & (top <= 8) & (side > 0) & (side < 6) & (code % 5 != 0) & (col % 19 < 17)
        header = (y < 13) | (x < 13)
        Y = np.where(ink, 38, np.where(row % 2, 211, 228))
        return np.where(header, 66, Y), np.where(header, 155, 128), np.where(header, 110, 128)

    if kind == "pan":
        Y, U, V = landscape(2 * t, t // 9, 17)
    elif kind == "fade":
        Y, U, V = landscape(0, t // 14, 4)
        f = min(32, t, 95 - t)
        Y, U, V = 16 + (Y - 16) * f // 32, 128 + (U - 128) * f // 32, 128 + (V - 128) * f // 32
    elif kind == "dark-grain":
        a = (x + 2 * t) % 192
        Y = 23 + y // 6 + np.where((a - 100) ** 2 + (y - 62) ** 2 < 600, 50, 0)
        U, V = 137 - y // 11, 120 + a // 17
    elif kind == "still-scroll":
        Y, U, V = screen(0, 3 * max(t - 45, 0), 3)
    elif kind == "flash-cut":
        if t < 57:
            Y, U, V = landscape(0, t, 13)
            if t == 24:
                Y = Y + 92
        else:
            Y, U, V = landscape(-3 * t, 42, 45)
            Y = 240 - Y
    elif kind == "thin-text":
        Y, U, V = screen(t, 0, 44)
        Y = np.where((x - 19 - t) ** 2 + (y - 87) ** 2 < 16, 201 - Y, Y)
    elif kind == "animation":
        a, b = x - t * 2 + 4, y - 42 - (t % 36 - 18) ** 2 // 12
        scale2 = a * a + b * b
        Y = np.where(y < 91, 178 + y // 4, 108 - (y - 92) // 2)
        Y = np.where(scale2 < 980, np.where(scale2 > 840, 29, 116 - a // 4), Y)
        Y = np.where((a + 10) ** 2 + (b + 14) ** 2 < 44, 228, Y)
        U, V = np.where(scale2 < 980, 92, 155), np.where(scale2 < 980, 187, 110)
    elif kind == "mixed-ui":
        base = landscape(t * 3, 11, 101)
        overlay = screen(0, 2 * t, 9)
        Y, U, V = (
            np.where((x >= 88) & (y > 8) & (y < 120), bg, fg) for bg, fg in zip(base, overlay)
        )
    else:
        raise ValueError(f"unknown pattern {kind}")
    for i, channel in enumerate((Y, U, V)):
        value = channel * scale
        if kind == "dark-grain":
            value = value + noise(x, y, t + i * 191, (10 if i == 0 else 4) * scale)
        if i:
            value = (
                value[::2, ::2] + value[1::2, ::2] + value[::2, 1::2] + value[1::2, 1::2] + 2
            ) // 4
        yield np.clip(value, 16 * scale, (240 if i else 235) * scale).astype(
            "<u2" if shift else "u1"
        )


def generate(root, kind, depth, fps, count=96):
    w, h = 192, 128
    name = f"{kind}-{depth}b-{fps.numerator}-{fps.denominator}-{count}f"
    path = root / (name + ".y4m")
    y, x = np.indices((h, w), dtype=np.int64)
    fmt = "420jpeg" if depth == 8 else "420p10"
    with path.open("wb") as stream:
        stream.write(
            f"YUV4MPEG2 W{w} H{h} F{fps.numerator}:{fps.denominator} Ip C{fmt} XCOLORRANGE=LIMITED\n".encode()
        )
        for t in range(count):
            stream.write(b"FRAME\n")
            for plane in pattern(kind, t, x, y, depth):
                stream.write(plane.tobytes())
    return dict(
        name=name,
        title_id=kind,
        input_sha256=digest(path),
        split="cal" if kind in CALIBRATION else "dev",
        **y4m(path),
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    folder = parser.parse_args().out
    folder.mkdir(exist_ok=True, parents=True)
    records = []
    for depth in (8, 10):
        for kind in CALIBRATION:
            records.append(generate(folder, kind, depth, Fraction(30)))
        for kind in VALIDATION:
            for fps in (Fraction(30000, 1001), Fraction(60000, 1001)):
                records.append(generate(folder, kind, depth, fps))
    split_check(records)
    write_json(folder / "patterns.json", records)


if __name__ == "__main__":
    main()
