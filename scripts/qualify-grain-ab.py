# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Time two full release builds on the same input streams."""

import json
import pathlib
import subprocess
import sys
import time

from kernel_stats import order

root = pathlib.Path(sys.argv[1])
bins = [pathlib.Path(build, "target/release/splot") for build in ("baseline", "candidate", "baseline")]
streams = {
    "grain": ("Noise_Ocean_1920x1080_60fps_filmgrain_qp135_130f.ivf",
              "Noise_Ocean_1920x1080_60fps_qp135_130f.ivf"),
    "palette": ("Slides1_1920x1080_30fps_8bit_420_screen_qp135_130f.ivf",
                "DOTA2_1920x1080_60_8bit_420_qp135_130f.ivf"),
}
for name in streams[sys.argv[2]]:
    for threads in (1, 7, 12):
        args = ["decode", root / name, "--output-format", "null", "--threads", str(threads),
                "--frame-delay", str(min(threads, 4))]
        for binary in bins[:2]:
            subprocess.run([binary, *args], check=True)
        for round_index in range(12):
            for side in order(round_index, True):
                start = time.monotonic_ns()
                subprocess.run([bins[side], *args], check=True)
                ns = time.monotonic_ns() - start
                print(json.dumps(dict(stream=name, threads=threads, round=round_index, side=side,
                                      elapsed_ns=ns)), flush=True)
