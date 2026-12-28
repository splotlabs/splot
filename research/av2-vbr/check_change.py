# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Check a controlled in-place change immediately after the CLI finishes analysis."""

import argparse
import subprocess
import tempfile
from pathlib import Path

from campaign import tool, y4m
from measure import verify_input
from smoke import SAMPLES


def run(binary, original, folder, grow=False):
    verify_input(original, SAMPLES["moving"])
    data = original.read_bytes()
    path = folder / "source.y4m"
    path.write_bytes(data)
    before = y4m(path)
    output = folder / "result.ivf"
    output.write_bytes(b"keep")
    cmd = [
        tool(binary),
        "encode",
        str(path),
        "-o",
        str(output),
        "--two-pass",
        "--preset",
        "10",
        "--progress",
        "off",
        "--threads",
        "1",
        "--bitrate",
        "96",
        "--stats",
    ]
    with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
        header = child.stdout.readline()
        if not header.startswith(b"frame,pts,qp,bits"):
            raise ValueError(f"missing stats header {header}")
        with path.open("rb+") as f:
            stride = 6 + 192 * 128 * 3 // 2
            if grow:
                f.seek(0, 2)
                f.write(data[-stride:])
            else:
                f.truncate(len(data) - stride)
        stats, err = child.communicate(timeout=120)
    after = y4m(path)
    print(
        binary,
        before["frames"],
        after["frames"],
        len(stats.splitlines()),
        child.returncode,
        output.stat().st_size,
        err.decode().strip(),
    )
    return (
        child.returncode != 0
        and b"different frame counts" in err
        and output.read_bytes() == b"keep"
    )


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binary")
    cli.add_argument("moving", type=Path)
    cli.add_argument("--grow", action="store_true")
    args = cli.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        if not run(args.binary, args.moving, Path(tmp), args.grow):
            raise SystemExit("did not reject or did not preserve the output")
