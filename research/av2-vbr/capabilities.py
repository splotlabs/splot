# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Compare pass behavior using the development fixtures without combining failed runs."""

import argparse
from pathlib import Path

from campaign import point, write_json
from smoke import SAMPLES


def run(args):
    tools = {"splot": "splot-stock", "avmdec": "avmdec", "frame_score": "frame-score"}
    args.out.mkdir(parents=True, exist_ok=False)
    summaries = []
    for case in args.engines:
        engine, binary, preset = case.split(",")
        if engine not in ("nyav2", "avm", "svt", "splot") or not Path(binary).name == binary:
            raise ValueError("unregistered encoder family or executable")
        for title, sha in SAMPLES.items():
            for n in (2, 1):
                name = f"{title}-{binary}-p{preset}-{n}p"
                params = {
                    "engine": engine,
                    "binary": binary,
                    "preset": int(preset),
                    "source": str(args.inputs.resolve() / f"{title}.y4m"),
                    "input_sha256": sha,
                    "keyint": 120,
                    "passes": n,
                    "threads": 1,
                    "cpus": [args.cpu],
                    "target_kbps": 96,
                    "timeout": args.timeout,
                    "title_id": title,
                    "split": "dev",
                    "audit": True,
                }
                try:
                    row = point(params, args.out / name, tools)
                    print(
                        name,
                        *(
                            row.get(f)
                            for f in ("cpu_s", "wall_s", "actual_kbps", "xpsnr_y", "keys")
                        ),
                        flush=True,
                    )
                    entry = {
                        k: row.get(k)
                        for k in (
                            "exe_sha256",
                            "ivf_sha256",
                            "raw_sha256",
                            "cpu_s",
                            "actual_kbps",
                            "xpsnr_y",
                            "xpsnr_611",
                            "analysis_bytes",
                            "frames",
                            "keys",
                        )
                    }
                except (ValueError, TimeoutError, OSError) as exc:
                    print(name, "BLOCKED", exc, flush=True)
                    entry = {"blocked": str(exc)}
                summaries.append({"id": name, **entry})
                write_json(args.out / "capabilities.json", summaries)
    if any("blocked" in r for r in summaries):
        raise SystemExit("Some results are blocked. Retain the process receipts.")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("inputs", type=Path)
    cli.add_argument("out", type=Path)
    cli.add_argument("engines", nargs="+", help="engine,binary,preset")
    cli.add_argument("--cpu", type=int, default=1)
    cli.add_argument("--timeout", type=int, default=1800)
    run(cli.parse_args())
