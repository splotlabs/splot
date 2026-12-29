"""One record per display, zero-based PTS. Use with Splot CLI Y4M input only."""
from fractions import Fraction
from itertools import accumulate
from pathlib import Path
import argparse
import hashlib
import json
import struct


def inspect(data, n, fps, target):
    if n < 1 or target <= 0 or fps <= 0 or len(data) < 32:
        raise ValueError("invalid input or short IVF header")
    sig, version, pos, codec, width, height, num, den, count = struct.unpack_from("<4sHH4sHHIII", data)
    if (sig, version, codec) != (b"DKIF", 0, b"AV02") or not 32 <= pos <= len(data):
        raise ValueError("invalid Splot IVF header")
    if not width or not height or not den or Fraction(num, den) != fps or count not in (0, n):
        raise ValueError("wrong dimensions, frame count or frame rate")
    sizes = []
    while pos < len(data):
        if len(data) - pos < 12:
            raise ValueError("truncated packet header")
        size, pts = struct.unpack_from("<IQ", data, pos)
        pos += 12
        if not size or pts != len(sizes) or size > len(data) - pos:
            raise ValueError("invalid size, cadence or truncated payload")
        sizes.append(8 * size)
        pos += size
    if len(sizes) != n:
        raise ValueError("unexpected number of display packets")
    used = list(accumulate(sizes))
    budget = 1000 * target * n / fps
    actual = used[-1] * fps / (1000 * n)
    return dict(sha256=hashlib.sha256(data).hexdigest(), displays=n, fps=str(fps),
                target_kbps=target, actual_kbps=float(actual),
                error_pct=float(100 * (actual / target - 1)), payload_bits=used[-1],
                first_above_title_budget=next((i+1 for i, size in enumerate(used) if size > budget), None),
                first_packet_bits=sizes[0], packets_2_through_33_bits=sum(sizes[1:33]),
                cumulative_pct={i:float(100 * used[i-1] / budget)
                                for i in sorted({1, 8, 9, 22, 33, 48, 96, 120, n}) if i <= n},
                packet_bits=sizes)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("ivf", type=Path)
    p.add_argument("frames", type=int)
    p.add_argument("fps", type=Fraction)
    p.add_argument("kbps", type=int)
    args = p.parse_args()
    print(json.dumps(inspect(args.ivf.read_bytes(), args.frames, args.fps, args.kbps), indent=2))
