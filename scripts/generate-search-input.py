#!/usr/bin/env python3
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Generate five 1280×720 inter frames for the SAD-row encoder trial."""

import argparse
from array import array
from pathlib import Path
import sys


def triangle(value):
    value %= 512
    return min(value, 511 - value)


def luma(x, y, frame):
    foreground = 240 <= x < 820 and 160 <= y < 620
    dx, dy = (7, -3) if foreground else (2, 1)
    mx, my = x + dx * frame, y + dy * frame
    texture = ((mx * 7919) ^ (my * 104729)) * 2654435761
    illumination = 10 * (frame % 2) if foreground else 0
    value = triangle((3 * mx + 2 * my) // 2 + ((texture >> 13) & 31))
    return min(235, max(16, value + illumination))


def write_plane(output, samples, depth):
    if depth == 8:
        output.write(bytes(samples))
    else:
        words = array("H", (value * 4 + (index & 3) for index, value in enumerate(samples)))
        if sys.byteorder != "little":
            words.byteswap()
        output.write(words)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("depth", type=int, choices=(8, 10))
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    width, height = (1280, 720)
    chroma = "420jpeg" if args.depth == 8 else "420p10"
    with args.output.open("wb") as output:
        output.write(f"YUV4MPEG2 W{width} H{height} F30:1 Ip A1:1 C{chroma}\n".encode())
        for frame in range(5):
            output.write(b"FRAME\n")
            luma_samples = (luma(x, y, frame) for y in range(height) for x in range(width))
            write_plane(output, luma_samples, args.depth)
            for plane in range(2):
                samples = (
                    triangle(2 * x + y + 64 * plane + 3 * frame) // 2 + 64
                    for y in range(height // 2)
                    for x in range(width // 2)
                )
                write_plane(output, samples, args.depth)


if __name__ == "__main__":
    main()
