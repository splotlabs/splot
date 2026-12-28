# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Check CLI two-pass file handling against a stock artifact and a separate AVM decoder."""

import argparse
import os
import subprocess as sp
import tempfile
from fractions import Fraction
from pathlib import Path

from campaign import run, tool, write_json
from check_change import run as mutate
from measure import digest, ivf, verify_input
from smoke import SAMPLES


def preflight(binary):
    for path in ["-"] + (["/dev/stdin"] if Path("/dev/stdin").exists() else []):
        for rc, msg in [("vbr", b"seekable input"), ("cbr", b"needs VBR")]:
            cmd = [binary, "encode", path, "--two-pass", "--rc", rc, "--bitrate", "200", "-o", "-"]
            with sp.Popen(cmd, stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.PIPE) as p:
                try:
                    p.wait(timeout=5)
                except sp.TimeoutExpired:
                    p.kill()
                    raise
                out, err = p.communicate(timeout=5)
                if p.returncode != 2 or out or msg not in err:
                    raise ValueError(f"{path} {rc} {err}")


def check(root, src, binary, n, threads, flags):
    root.mkdir()
    args = [
        binary,
        "encode",
        str(src),
        "--limit",
        str(n),
        "--preset",
        "8",
        "--bitrate",
        "96",
        "--two-pass",
        "--progress",
        "off",
        "--stats",
        "--threads",
        str(threads),
        *flags.split(),
        "-o",
        "out.ivf",
    ]
    run(args, root, "encode", 600)
    stream = root / "out.ivf"
    size = (128, 85) if "--resize-denominator" in flags else (192, 128)
    bits, _ = ivf(stream, n, Fraction(30), size)
    run([binary, "validate", "--strict", "out.ivf"], root, "validate", 300)
    return {
        "ivf": digest(stream),
        "stats": digest(root / "encode.stdout"),
        "payload_bytes": sum(bits) // 8,
        "size": size,
    }


def decoded(root, binary, n, depth, size):
    for name, cmd in (
        ("avm", [tool("avmdec"), "--threads=1", "--rawvideo", f"--output-bit-depth={depth}"]),
        ("local", [binary, "decode", "--output-format", "raw", "--threads", "1"]),
    ):
        run([*cmd, "-o", name + ".yuv", "out.ivf"], root, name, 300)
    raw = root / "avm.yuv"
    w, h = size
    samples = w * h + 2 * ((w + 1) // 2) * ((h + 1) // 2)
    if raw.stat().st_size != n * samples * (1 if depth == 8 else 2):
        raise ValueError("unexpected decoded dimensions or count")
    result = digest(raw)
    if result != digest(root / "local.yuv"):
        raise ValueError("decoder disagreement")
    return result


def compare(opts):
    if any(k.startswith("SPLOT_RND_") or k == "SPLOT_OBSERVE" for k in os.environ):
        raise ValueError("unexpected experiment")
    stock, new = map(tool, [opts.stock, opts.new])
    output = opts.out.resolve()
    output.mkdir(parents=True, exist_ok=False)
    sources = {k: (opts.inputs / f"{k}.y4m").resolve() for k in SAMPLES}
    for key, path in sources.items():
        verify_input(path, SAMPLES[key])
    docs = {
        "base": digest(stock),
        "head": digest(new),
        "oracle": digest(tool("avmdec")),
        "inputs": SAMPLES,
        "rows": {},
    }
    preflight(new)
    for grow in [False, True]:
        for _ in range(opts.replays):
            with tempfile.TemporaryDirectory() as tmp:
                if not mutate(new, sources["moving"], Path(tmp), grow):
                    raise ValueError("failed in-place change")
    for title, source in sources.items():
        for label, n, flags in [
            ("normal", 96, ""),
            ("resize", 17, "--resize-denominator 12"),
            ("ld", 7, "--low-delay"),
        ]:
            name = title + "-" + label
            for kind, binary in (("base", stock), ("head", new)):
                for threads in (1, 4):
                    folder = output / f"{name}-{kind}-{threads}"
                    row = check(folder, source, binary, n, threads, flags)
                    if docs["rows"].setdefault(name, row.copy()) != row:
                        raise ValueError(f"mismatch at {folder}: {row}")
            docs["rows"][name]["raw"] = decoded(
                folder, new, n, 10 if title == "zoom10" else 8, row["size"]
            )
            print(name, row["payload_bytes"], row["ivf"][:16], flush=True)
            write_json(output / "comparison.json", docs)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("stock")
    cli.add_argument("new")
    cli.add_argument("inputs", type=Path)
    cli.add_argument("out", type=Path)
    cli.add_argument("--replays", type=int, default=3)
    compare(cli.parse_args())
