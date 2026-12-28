# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Score confirmed decodes offline with optional independent metrics. Y4M input, no transcoder."""

import argparse
import importlib.metadata
import json
import math
import statistics
import subprocess
import tempfile
from fractions import Fraction
from pathlib import Path

from campaign import header, tool, write_json, y4m
from measure import digest, read_csv, verify_input


def raw(source, meta, root, label):
    width, height, depth = (meta[k] for k in ("width", "height", "depth"))
    fps = float(Fraction(meta["fps"]))
    dest = root / f"{label}_{width}x{height}_{depth}b_420_709_{fps}fps.yuv"
    samples = width * height * 3 // 2
    size = samples * (2 if depth > 8 else 1)
    with dest.open("xb") as writer, source.open("rb") as reader:
        header(reader)
        for _ in range(meta["frames"]):
            if reader.readline(4096).split()[:1] != [b"FRAME"]:
                raise ValueError(f"{label} bad frame header")
            frame = reader.read(size)
            if len(frame) != size:
                raise ValueError(f"{label} truncated")
            writer.write(frame)
        if reader.read(1):
            raise ValueError(f"{label} extra data")
    return dest


def msssim(source, decoded, meta):
    import numpy as np
    import torch
    from pytorch_msssim import ms_ssim

    w, h, b, n = (meta[k] for k in ("width", "height", "depth", "frames"))
    win = 7 if min(h, w) <= 160 else 11
    if min(h, w) <= 16 * (win - 1):
        raise ValueError("insufficient dimensions for five-scale MS-SSIM")

    def planes(path):
        arr = np.memmap(path, mode="r", dtype="<u2" if b > 8 else "u1", shape=(n, h * w * 3 // 2))
        return arr[:, : w * h].reshape(n, 1, h, w)

    ref, test = planes(source), planes(decoded)
    scores = []
    with torch.inference_mode():
        for i in range(0, n, 4):
            a, c = (torch.tensor(x[i : i + 4], dtype=torch.float32) for x in (ref, test))
            scores.extend(
                ms_ssim(a, c, data_range=2**b - 1, win_size=win, size_average=False).tolist()
            )
    mean = statistics.fmean(scores)
    if len(scores) != n or not 0 <= mean < 1:
        raise ValueError("saturated MS-SSIM or missing scores")
    return {
        "ms_ssim": -10 * math.log10(1 - mean),
        "ms_ssim_mean": mean,
        "window": win,
        "ms_ssim_version": importlib.metadata.version("pytorch-msssim"),
    }


def cvvdp(source, decoded, meta):
    import pycvvdp
    import torch

    if (
        importlib.metadata.version("cvvdp") != "0.5.8"
        or torch.__version__.split("+")[0] != "2.16.0"
    ):
        raise ValueError("expected cvvdp 0.5.8 with PyTorch 2.16.0")
    display = "standard_fhd"
    resize = "bilinear"
    model = pycvvdp.cvvdp(display_name=display, device="cpu", quiet=True)
    view = pycvvdp.video_source_yuv_file(
        str(decoded),
        str(source),
        display_photometry=display,
        full_screen_resize=resize,
        resize_resolution=(1920, 1080),
        retain_aspect_ratio=True,
    )
    size = view.get_video_size()
    if size[2] != meta["frames"] or view.get_frames_per_second() != float(Fraction(meta["fps"])):
        raise ValueError("CVVDP input mismatch")
    with torch.inference_mode():
        quality, _ = model.predict_video_source(view)
    quality = float(quality)
    if not math.isfinite(quality):
        raise ValueError("nonfinite CVVDP")
    return {
        "cvvdp": quality,
        "display": display,
        "geometry_h_w_f": list(size),
        "resize": resize,
        "cvvdp_version": "0.5.8",
    }


def evaluate(folder, metrics, temp=None, decoder="avmdec", ssim="offline-ssimulacra"):
    folder = Path(folder).resolve()
    data = json.loads((folder / "scored.json").read_text())
    source = Path(data["source"])
    verify_input(source, data["input_sha256"])
    meta = y4m(source)
    if (
        any(v != data[k] for k, v in meta.items())
        or meta["full_range"]
        or (meta["width"] | meta["height"]) & 1
    ):
        raise ValueError("requires matched, even, limited-range 4:2:0")
    stream = folder / "out.ivf"
    verify_input(stream, data["ivf_sha256"])
    decoder = tool(decoder)
    verify_input(decoder, data["avmdec_sha256"])
    result = {
        k: data[k] for k in ("input_sha256", "ivf_sha256", "raw_sha256", "frames", "fps", "depth")
    }
    with tempfile.TemporaryDirectory(dir=temp) as td:
        root = Path(td)
        decoded = root / "decoded.y4m"
        subprocess.run(
            [decoder, "-t", "1", f"--output-bit-depth={meta['depth']}", "-o", decoded, stream],
            check=True,
            capture_output=True,
        )
        measured = y4m(decoded, raw=True)
        if measured["raw_sha256"] != data["raw_sha256"] or any(
            measured[k] != meta[k] for k in ("width", "height", "depth", "frames")
        ):
            raise ValueError("scored raw data differ")
        if "ssimulacra2" in metrics:
            csv = folder / "ssimulacra2.csv"
            with csv.open("w") as out:
                subprocess.run([tool(ssim), source, decoded], check=True, stdout=out)
            rows = read_csv(csv)
            values = [float(row["ssimulacra2"]) for row in rows[:-1]]
            if (
                rows[-1]["kind"] != "video"
                or int(rows[-1]["index"]) != meta["frames"]
                or [int(row["index"]) for row in rows[:-1]] != list(range(0, meta["frames"], 2))
            ):
                raise ValueError("incomplete SSIMULACRA2 samples")
            mean = statistics.fmean(values)
            if not math.isclose(mean, float(rows[-1]["ssimulacra2"]), abs_tol=1e-8):
                raise ValueError("SSIMULACRA2 aggregation")
            result.update(
                ssimulacra2=mean, ssimulacra2_sha256=digest(tool(ssim)), sample_start=0, stride=2
            )
        if metrics & {"ms_ssim", "cvvdp"}:
            import torch

            torch.set_num_threads(1)
            result.update(torch=torch.__version__)
            a, b = (
                raw(path, meta, root, kind) for path, kind in ((source, "ref"), (decoded, "test"))
            )
            if "ms_ssim" in metrics:
                result.update(msssim(a, b, meta))
            if "cvvdp" in metrics:
                result.update(cvvdp(a, b, meta))
    path = folder / "perception.json"
    if path.exists():
        old = json.loads(path.read_text())
        if any(old.get(k, v) != v for k, v in result.items()):
            raise ValueError("measurement changed")
        result = {**old, **result}
    write_json(path, result)
    return result


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("folders", nargs="+", type=Path)
    cli.add_argument(
        "--metrics",
        nargs="+",
        choices=("ms_ssim", "ssimulacra2", "cvvdp"),
        default=["ms_ssim", "ssimulacra2", "cvvdp"],
    )
    cli.add_argument("--temp", type=Path)
    cli.add_argument("--decoder", default="avmdec")
    cli.add_argument("--ssim", default="offline-ssimulacra")
    args = cli.parse_args()
    for folder in args.folders:
        print(
            folder,
            json.dumps(evaluate(folder, set(args.metrics), args.temp, args.decoder, args.ssim)),
            flush=True,
        )
