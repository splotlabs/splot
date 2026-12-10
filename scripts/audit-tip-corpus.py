# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Retain release decodes of the exact AVM TIP corpus vector."""

import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys

CORPUS = "08156b87d9912794a4a5530d20ea2b432d66772d"
VECTOR = "avm.poc.96x64.l3.tip-chroma-deblock-qidx.obu"
SOURCE_SHA = "f34e041cb197a704fbcecb9976dca2dff7561d79bc3b3a3021b2f9b66a7bdca2"
EXPECTED = "1cdf3cd38d12c240809cd19bdb8227cf"


def build(root):
    subprocess.run(["cargo", "build", "--release", "--locked", "-p", "splot-cli"],
                   cwd=root, check=True)
    return root / "target/release/splot"


def main():
    out = Path(sys.argv[-1]).resolve()
    trees = [("B", Path.cwd())]
    comparison = len(sys.argv) == 3
    if comparison:
        trees.insert(0, ("A", Path(sys.argv[1]).resolve()))
    out.mkdir()
    corpus = out.parent / "audit-corpus"
    subprocess.run(["git", "init", "--quiet", str(corpus)], check=True)
    subprocess.run(["git", "fetch", "--depth", "1",
                    "https://code.videolan.org/videolan/dav2d-test-data.git", CORPUS],
                   cwd=corpus, check=True)
    subprocess.run(["git", "checkout", "--detach", CORPUS], cwd=corpus, check=True)
    source, = corpus.rglob(VECTOR)
    assert hashlib.sha256(source.read_bytes()).hexdigest() == SOURCE_SHA
    stream = out / VECTOR
    shutil.copyfile(source, stream)
    result = {"corpus": CORPUS, "stream_sha256": SOURCE_SHA,
              "expected_md5": EXPECTED, "outputs": {}}
    subprocess.run(["lscpu"], check=True)
    for label, root in trees:
        binary = build(root)
        raw = out / f"{label}.yuv"
        subprocess.run([binary, "decode", "--threads=1", "--output-format=raw",
                        f"--output={raw}", stream], check=True)
        with (out / f"{label}.frames.json").open("w") as hashes:
            subprocess.run([binary, "decode", "--threads=1", "--output-format=hash",
                            "--json", stream], stdout=hashes, check=True)
        data = raw.read_bytes()
        result["outputs"][label] = {
            "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root,
                                                text=True).strip(),
            "sha256": hashlib.sha256(data).hexdigest(),
            "md5": hashlib.md5(data, usedforsecurity=False).hexdigest(),
            "bytes": len(data),
        }
        (out / "manifest.json").write_text(json.dumps(result, indent=2) + "\n")
    print(result, flush=True)
    if not comparison:
        assert result["outputs"]["B"]["md5"] == EXPECTED, "Decoded TIP output does not match the oracle."


if __name__ == "__main__":
    main()
