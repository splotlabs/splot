# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Generate composition fixtures and independent filter oracles for global atlas streams.

Run this script with --stage DIR and --avmdec PATH (or --splot PATH to verify
existing checked-in streams against the recorded AVM native layer SHA-256s).
The source streams come from generate.py atlas-fixtures. The oracle used AVM
commit 457cd58681a747465661baccb1f32095bc5b7774 (1.0.0-33-g457cd58681). Its
arm64 Release build used Ninja, CONFIG_AV2_ENCODER=0, ENABLE_TESTS=0, and
ENABLE_DOCS=0. AVM decodes native pictures. This script calculates composite
goldens independently for limited-range BT.709 with nearest, bilinear, and
Lanczos3 (radius 3) resampling policies.
"""
import argparse
from hashlib import sha256
import math
import os
from pathlib import Path
import shutil
import struct
import subprocess
from typing import NamedTuple

from atlas import atlas, frame, obus


class Region(NamedTuple):
    x: int
    y: int
    width: int
    height: int


CANVAS = (144, 64)
LAYOUTS = {
    "multistream-side-by-side": (
        (Region(0, 0, 64, 64), Region(64, 0, 80, 64)),
        (Region(4, 2, 88, 64), Region(82, 8, 68, 64)),
    ),
    "alpha-paired": (
        (Region(20, 8, 64, 48), Region(12, 2, 100, 64)),
        (Region(66, 14, 48, 50), Region(48, 0, 108, 68)),
    ),
}
SEED_SHA256 = {
    8: "2e5c2565be54bb7a5c6d51082e4385ba7879c381dd4b4ff2dc8dc5e0d84f7544",
    10: "efb64e2d9bbab5cfa7c3f18a6cdce218350bf29c6b02dacd0ff3bb6faea1f40b",
}
NATIVE_SHA256 = {
    8: {
        3: "a76f8a3d2bd55c7af06aa183f96977f144498c31587aa62a8bdcbe4534cb3fbe",
        7: "24f5d1b318ed0085b36d6371c3ff331fb4ec329b1ca252e93b40232b1e9f1d4a",
    },
    10: {
        2: "a19c49839344102ea1dc266b86c2943e47ae2746145326bfa01f14f0819f507b",
        9: "366d1de38bc4faa23e6b65e81e9cd07ecfefd5f0c3ed163d459c4c561a2baac5",
    },
}
FILTERS = ("nearest", "bilinear", "lanczos3")


def with_layouts(seed, layouts, alpha, layers):
    output = bytearray()
    replacements = iter(layouts)
    for obu in obus(seed):
        if obu[:2] == b"\xc4\x1f":
            obu = atlas(4 if alpha else 3, layers, rectangles=next(replacements))
        output += frame(obu)
    assert next(replacements, None) is None
    return output


def resolve_executable(spec):
    if "/" in spec or os.sep in spec or (os.altsep and os.altsep in spec):
        resolved = Path(spec).resolve()
        if not resolved.is_file():
            raise FileNotFoundError(f"executable not found: {spec}")
        return str(resolved)
    found = shutil.which(spec)
    if found is None:
        raise FileNotFoundError(f"executable not found in PATH: {spec}")
    return found


def native_frames(decoder, path, depth, layers):
    command = [
        resolve_executable(decoder),
        "--all-layers",
        "--rawvideo",
        "--i420",
        f"--output-bit-depth={depth}",
        "-o",
        "-",
        str(path),
    ]
    # nosemgrep: python.lang.security.audit.dangerous-subprocess-use-audit
    raw = subprocess.run(command, check=True, shell=False, stdout=subprocess.PIPE).stdout
    # The 10-bit seed repeats its five presentation times at a closed key.
    # AVM emits two frames from each layer at a delayed output event.
    emission = [0, 1] * 4 if depth == 8 else [0, 1, 0, 1, 0, 0, 1, 1, 0, 1] * 2
    frames = [[], []]
    digest = [sha256(), sha256()]
    pos = 0
    for layer_index in emission:
        width = (64, 80)[layer_index]
        sizes = (width * 64, width * 16, width * 16)
        planes = []
        stride = 1 if depth == 8 else 2
        for count in sizes:
            data = raw[pos:pos + count * stride]
            digest[layer_index].update(data)
            planes.append(struct.unpack(f"<{count}{'B' if depth == 8 else 'H'}", data))
            pos += len(data)
        frames[layer_index].append(planes)
    if pos != len(raw):
        raise ValueError(f"unexpected native raw length: parsed {pos} of {len(raw)} bytes")
    print("  native SHA-256 per xlayer:", [(x, d.hexdigest()) for x, d in zip(layers, digest)])
    return zip(*frames, strict=True)


def native_frames_splot(splot_bin, path, depth, layers):
    executable = resolve_executable(splot_bin)
    frames = [[], []]
    stride = 1 if depth == 8 else 2
    for layer_index, xlayer in enumerate(layers):
        command = [
            executable,
            "decode",
            str(path),
            "--output-format",
            "raw",
            "--extended-layer",
            str(xlayer),
            "--threads",
            "1",
            "-o",
            "-",
        ]
        # nosemgrep: python.lang.security.audit.dangerous-subprocess-use-audit
        raw = subprocess.run(command, check=True, shell=False, stdout=subprocess.PIPE).stdout
        digest = sha256(raw).hexdigest()
        expected = NATIVE_SHA256[depth][xlayer]
        if digest != expected:
            raise ValueError(f"xlayer {xlayer} native SHA-256 mismatch: {digest} != {expected}")
        width = (64, 80)[layer_index]
        sizes = (width * 64, width * 16, width * 16)
        frame_bytes = sum(sizes) * stride
        if len(raw) % frame_bytes != 0:
            raise ValueError(f"xlayer {xlayer} raw byte count {len(raw)} is not a multiple of {frame_bytes}")
        pos = 0
        while pos < len(raw):
            planes = []
            for count in sizes:
                data = raw[pos:pos + count * stride]
                planes.append(struct.unpack(f"<{count}{'B' if depth == 8 else 'H'}", data))
                pos += len(data)
            frames[layer_index].append(planes)
    print("  native SHA-256 verified per xlayer:", [(x, NATIVE_SHA256[depth][x]) for x in layers])
    return zip(*frames, strict=True)


def f32(value):
    return struct.unpack("<f", struct.pack("<f", value))[0]


def round_half_away(value):
    return math.floor(value + 0.5) if value >= 0.0 else -math.floor(-value + 0.5)


def sinc_f64(x):
    if x == 0.0:
        return 1.0
    px = math.pi * x
    return math.sin(px) / px


def lanczos3_f64(x):
    ax = abs(x)
    if ax < 3.0:
        return sinc_f64(ax) * sinc_f64(ax / 3.0)
    return 0.0


def build_weights_f64(in_size, out_size, filter_name):
    """Independent continuous-support 1D weights in f64."""
    if filter_name == "bilinear":
        if in_size < out_size:
            scale = in_size / out_size
            last = in_size - 1
            rows = []
            for i in range(out_size):
                center = min(max((i + 0.5) * scale - 0.5, 0.0), float(last))
                left = int(math.floor(center))
                frac = center - left
                if left == last or frac == 0.0:
                    rows.append((left, [1.0]))
                else:
                    rows.append((left, [1.0 - frac, frac]))
            return rows
        denom = 2 * out_size
        support = 2 * in_size
        rows = []
        for i in range(out_size):
            center_num = (2 * i + 1) * in_size - out_size
            lower = center_num - support
            start = 0 if lower < 0 else (lower // denom + 1)
            end = min((center_num + support + denom - 1) // denom, in_size)
            vals = [float(support - abs(center_num - k * denom)) for k in range(start, end)]
            inv = 1.0 / sum(vals)
            rows.append((start, [v * inv for v in vals]))
        return rows

    assert filter_name == "lanczos3"
    denom = 2 * out_size
    scale = in_size / out_size
    cutoff = max(scale, 1.0)
    support = 6 * in_size if in_size > out_size else 6 * out_size
    rows = []
    for i in range(out_size):
        center_num = (2 * i + 1) * in_size - out_size
        lower = center_num - support
        start = 0 if lower < 0 else (lower // denom + 1)
        end = min((center_num + support + denom - 1) // denom, in_size)
        center = (i + 0.5) * scale - 0.5
        vals = [lanczos3_f64(abs(k - center) / cutoff) for k in range(start, end)]
        inv = 1.0 / sum(vals)
        rows.append((start, [v * inv for v in vals]))
    return rows


def quantize_q15(weights):
    scale = 32768.0
    qs = [min(max(round_half_away(f32(w) * scale), -32768), 32767) for w in weights]
    residual = 32768 - sum(qs)
    if residual != 0 and qs:
        order = sorted(range(len(qs)), key=lambda idx: abs(qs[idx]), reverse=True)
        for idx in order:
            if residual > 0:
                delta = min(residual, 32767 - qs[idx])
            else:
                delta = max(residual, -32768 - qs[idx])
            qs[idx] += delta
            residual -= delta
            if residual == 0:
                break
    return qs


def sinc_f32(x):
    if x == 0.0:
        return f32(1.0)
    px = f32(f32(math.pi) * x)
    return f32(f32(math.sin(px)) / px)


def lanczos3_f32(x):
    ax = abs(x)
    if ax < f32(3.0):
        return f32(sinc_f32(ax) * sinc_f32(f32(ax * f32(f32(1.0) / f32(3.0)))))
    return f32(0.0)


def build_weights_q15(in_size, out_size, filter_name):
    """Independent 1D policy weights: exact rational bounds, f64-derived f32 Lanczos3 taps normalized in f64."""
    if filter_name == "bilinear":
        return [(s, quantize_q15(ws)) for s, ws in build_weights_f64(in_size, out_size, "bilinear")]

    assert filter_name == "lanczos3"
    denom = 2 * out_size
    cutoff = max(in_size / out_size, 1.0)
    fscale = f32(1.0 / cutoff)
    support = 6 * in_size if in_size > out_size else 6 * out_size
    rows = []
    for i in range(out_size):
        center_num = (2 * i + 1) * in_size - out_size
        lower = center_num - support
        start = 0 if lower < 0 else (lower // denom + 1)
        end = min((center_num + support + denom - 1) // denom, in_size)
        vals = [
            lanczos3_f32(f32(abs(f32((k * denom - center_num) / float(denom))) * fscale))
            for k in range(start, end)
        ]
        inv = 1.0 / sum(vals)
        ws = [f32(v * inv) for v in vals]
        nz = [idx for idx, w in enumerate(ws) if w != 0.0]
        if nz:
            start += nz[0]
            ws = ws[nz[0]:nz[-1] + 1]
        rows.append((start, quantize_q15(ws)))
    return rows


def resample_plane_q15(plane, src_w, src_h, dst_w, dst_h, filter_name, depth):
    if src_w == dst_w and src_h == dst_h:
        return list(plane)
    max_val = (1 << depth) - 1
    current = list(plane)
    cur_w, cur_h = src_w, src_h
    if cur_h != dst_h:
        v_weights = build_weights_q15(cur_h, dst_h, filter_name)
        out = [0] * (cur_w * dst_h)
        for y, (start, qs) in enumerate(v_weights):
            base = y * cur_w
            for x in range(cur_w):
                acc = 16384
                for j, q in enumerate(qs):
                    acc += current[(start + j) * cur_w + x] * q
                val = acc >> 15
                out[base + x] = 0 if val < 0 else (max_val if val > max_val else val)
        current, cur_h = out, dst_h
    if cur_w != dst_w:
        h_weights = build_weights_q15(cur_w, dst_w, filter_name)
        out = [0] * (dst_w * cur_h)
        for y in range(cur_h):
            sbase = y * cur_w
            dbase = y * dst_w
            for x, (start, qs) in enumerate(h_weights):
                acc = 16384
                for j, q in enumerate(qs):
                    acc += current[sbase + start + j] * q
                val = acc >> 15
                out[dbase + x] = 0 if val < 0 else (max_val if val > max_val else val)
        current = out
    return current


def resample_plane_f64(plane, src_w, src_h, dst_w, dst_h, filter_name, depth):
    """Independent separable f64 reference clamping between passes to representable sample range."""
    if src_w == dst_w and src_h == dst_h:
        return list(plane)
    max_val = (1 << depth) - 1
    current = [float(v) for v in plane]
    cur_w, cur_h = src_w, src_h
    if cur_h != dst_h:
        v_weights = build_weights_f64(cur_h, dst_h, filter_name)
        out = [0.0] * (cur_w * dst_h)
        for y, (start, ws) in enumerate(v_weights):
            base = y * cur_w
            for x in range(cur_w):
                val = sum(current[(start + j) * cur_w + x] * w for j, w in enumerate(ws))
                out[base + x] = min(max(val, 0.0), float(max_val))
        current, cur_h = out, dst_h
    if cur_w != dst_w:
        h_weights = build_weights_f64(cur_w, dst_w, filter_name)
        out = [0.0] * (dst_w * cur_h)
        for y in range(cur_h):
            sbase = y * cur_w
            dbase = y * dst_w
            for x, (start, ws) in enumerate(h_weights):
                val = sum(current[sbase + start + j] * w for j, w in enumerate(ws))
                out[dbase + x] = min(max(val, 0.0), float(max_val))
        current = out
    return [min(max(round_half_away(v), 0), max_val) for v in current]


def sample(plane, native_width, rect, x, y, subsample):
    # Coordinates are relative to the whole segment, including any clipped part.
    sx = (x - rect.x // subsample) * (native_width // subsample) // (rect.width // subsample)
    sy = (y - rect.y // subsample) * (64 // subsample) // (rect.height // subsample)
    return plane[sy * (native_width // subsample) + sx]


def covers(rect, x, y):
    return rect.x <= x < rect.x + rect.width and rect.y <= y < rect.y + rect.height


def composite(frames, regions, alpha, depth, filter_name="nearest", float_ref=False):
    """Evaluate each canvas sample independently in its declared presentation format."""
    if filter_name == "nearest":
        planes = []
        alpha_max = 1 << depth
        for plane in range(3):
            scale = 1 if plane == 0 else 2
            samples = []
            black = (16 if plane == 0 else 128) << (depth - 8)
            for y in range(CANVAS[1] // scale):
                for x in range(CANVAS[0] // scale):
                    luma_x, luma_y = x * scale, y * scale
                    value = black
                    if not alpha and covers(regions[0], luma_x, luma_y):
                        value = sample(frames[0][plane], 64, regions[0], x, y, scale)
                    if covers(regions[1], luma_x, luma_y):
                        texture = sample(frames[1][plane], 80, regions[1], x, y, scale)
                        opacity = alpha_max
                        if alpha and covers(regions[0], luma_x, luma_y):
                            opacity = sample(frames[0][0], 64, regions[0], luma_x, luma_y, 1)
                        value = (value * (alpha_max - opacity) + texture * opacity + alpha_max // 2) // alpha_max
                    samples.append(value)
            planes.append(struct.pack(f"<{len(samples)}{'B' if depth == 8 else 'H'}", *samples))
        return planes

    resampler = resample_plane_f64 if float_ref else resample_plane_q15
    resized_alpha = None
    if alpha:
        resized_alpha = resampler(
            frames[0][0], 64, 64, regions[0].width, regions[0].height, filter_name, depth
        )
    planes = []
    alpha_max = 1 << depth
    for plane in range(3):
        scale = 1 if plane == 0 else 2
        tex0 = None
        if not alpha:
            tex0 = resampler(
                frames[0][plane],
                64 // scale,
                64 // scale,
                regions[0].width // scale,
                regions[0].height // scale,
                filter_name,
                depth,
            )
        tex1 = resampler(
            frames[1][plane],
            80 // scale,
            64 // scale,
            regions[1].width // scale,
            regions[1].height // scale,
            filter_name,
            depth,
        )
        samples = []
        black = (16 if plane == 0 else 128) << (depth - 8)
        for y in range(CANVAS[1] // scale):
            for x in range(CANVAS[0] // scale):
                luma_x, luma_y = x * scale, y * scale
                value = black
                if tex0 is not None and covers(regions[0], luma_x, luma_y):
                    lx = x - regions[0].x // scale
                    ly = y - regions[0].y // scale
                    value = tex0[ly * (regions[0].width // scale) + lx]
                if covers(regions[1], luma_x, luma_y):
                    lx = x - regions[1].x // scale
                    ly = y - regions[1].y // scale
                    texture = tex1[ly * (regions[1].width // scale) + lx]
                    opacity = alpha_max
                    if resized_alpha is not None and covers(regions[0], luma_x, luma_y):
                        ax = luma_x - regions[0].x
                        ay = luma_y - regions[0].y
                        opacity = resized_alpha[ay * regions[0].width + ax]
                    value = (value * (alpha_max - opacity) + texture * opacity + alpha_max // 2) // alpha_max
                samples.append(value)
        planes.append(struct.pack(f"<{len(samples)}{'B' if depth == 8 else 'H'}", *samples))
    return planes


def generate(valid, stage, avmdec, splot_bin, selected_filters, check_float):
    if stage is not None:
        stage.mkdir(parents=True, exist_ok=True)
    for depth, layers in ((8, (3, 7)), (10, (2, 9))):
        seed = (valid / f"syn-atlas-multistream-{depth}bit.obu").read_bytes()
        seed_digest = sha256(seed).hexdigest()
        if seed_digest != SEED_SHA256[depth]:
            raise ValueError(f"seed {depth}-bit SHA-256 mismatch: {seed_digest} != {SEED_SHA256[depth]}")
        for name, layouts in LAYOUTS.items():
            alpha = name == "alpha-paired"
            expected_data = bytes(with_layouts(seed, layouts, alpha, layers))
            if stage is not None:
                path = stage / f"syn-atlas-{name}-{depth}bit.obu"
                data = expected_data
                path.write_bytes(data)
            else:
                path = valid / f"syn-atlas-{name}-{depth}bit.obu"
                data = path.read_bytes()
                if data != expected_data:
                    raise ValueError(f"{path.name} does not match expected generated layout bytes")
            print(path.name, sha256(data).hexdigest(), flush=True)
            frame_list = list(
                native_frames(avmdec, path, depth, layers)
                if avmdec is not None
                else native_frames_splot(splot_bin, path, depth, layers)
            )
            for filter_name in selected_filters:
                digest = sha256()
                per_plane = [sha256() for _ in range(3)]
                max_float_delta = 0
                for index, pictures in enumerate(frame_list):
                    layout = layouts[int(index >= (2 if depth == 8 else 5))]
                    planes = composite(pictures, layout, alpha, depth, filter_name=filter_name)
                    for samples, plane_digest in zip(planes, per_plane):
                        plane_digest.update(samples)
                        digest.update(samples)
                    if check_float and filter_name != "nearest":
                        fplanes = composite(
                            pictures, layout, alpha, depth, filter_name=filter_name, float_ref=True
                        )
                        fmt = "B" if depth == 8 else "H"
                        for qraw, fraw in zip(planes, fplanes):
                            n = len(qraw) // (1 if depth == 8 else 2)
                            qvals = struct.unpack(f"<{n}{fmt}", qraw)
                            fvals = struct.unpack(f"<{n}{fmt}", fraw)
                            for qv, fv in zip(qvals, fvals):
                                max_float_delta = max(max_float_delta, abs(qv - fv))
                print(f"  [{filter_name}] composed I420 SHA-256:", digest.hexdigest())
                print(f"  [{filter_name}] composed Y, U, V SHA-256:", [d.hexdigest() for d in per_plane])
                if check_float and filter_name != "nearest":
                    print(f"  [{filter_name}] max |Q15 - f64_sep| delta:", max_float_delta)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    decoder_group = parser.add_mutually_exclusive_group(required=True)
    decoder_group.add_argument("--avmdec", type=str)
    decoder_group.add_argument("--splot", type=str)
    parser.add_argument("--stage", type=Path)
    parser.add_argument("--filter", choices=(*FILTERS, "all"), default="nearest")
    parser.add_argument("--check-float", action="store_true")
    parser.add_argument("--valid", type=Path, default=Path(__file__).resolve().parents[2] / "tests/conformance/vectors/valid")
    args = parser.parse_args()
    selected = FILTERS if args.filter == "all" else (args.filter,)
    generate(args.valid, args.stage, args.avmdec, args.splot, selected, args.check_float)
