# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Apply the event probe only to the pinned research driver with paired observations."""

import argparse
import difflib
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str((ROOT if (ROOT / "timing").is_dir() else ROOT.parent) / "timing"))
import instrument as probe
from native import campaign, digest, verify_input

DRIVER_SHA = "708811f38a282aee6bbd2b9973fad389b87a57c5fdb70844667498de3e0f56b5"


def modified(source):
    markers = [
        ("    let denoise_active = req.denoise_noise_level", probe.START),
        (
            "        ctx(input.rewind(), || {",
            "        trace_analysis = Some((trace_origin.elapsed().as_nanos(), setup.first_pass.len()));\n",
        ),
        ("    let mut encoder = ctx(Encoder::new(", probe.SPLIT),
        ("        on_event(EncodeEvent::Packet(packet));", probe.PACKET),
        (
            "    encoder.flush().map_err(|e| e.to_string())?;",
            "    let trace_flush = trace_origin.elapsed().as_nanos();\n",
        ),
        (
            "    let mut output = match writer {",
            "    let trace_drained = trace_origin.elapsed().as_nanos();\n",
        ),
        (
            "    ctx(pending.publish(output.get_mut()), || {",
            "    let trace_writer = trace_origin.elapsed().as_nanos();\n",
        ),
    ]
    position = -1
    for anchor, code in markers:
        if source.count(anchor) != 1 or source.index(anchor) <= position:
            raise ValueError(f"unrecognized driver marker {anchor}")
        source = source.replace(anchor, code + anchor)
        position = source.index(anchor)
    finish = "    })\n}\n\nfn first_pass("
    if source.count(finish) != 1 or source.index(finish) <= position:
        raise ValueError("unexpected publication")
    return source.replace(finish, probe.END)


def install_patch(repo, folder, revision, transform, record):
    branch = probe.verify_repo(repo, revision, False)
    driver = repo / probe.DRIVER
    original = digest(driver)
    source = driver.read_text()
    result = transform(source)
    if folder.is_relative_to(repo):
        raise ValueError("keep probe provenance outside the source checkout")
    folder.mkdir()
    patch = folder / "driver.patch"
    patch.write_text(
        "".join(
            difflib.unified_diff(
                source.splitlines(True),
                result.splitlines(True),
                "a/" + probe.DRIVER,
                "b/" + probe.DRIVER,
            )
        )
    )
    probe.git(repo, "apply", "--check", str(patch))
    probe.git(repo, "apply", str(patch))
    probe.verify_repo(repo, revision, True)
    campaign.write_json(
        folder / "source.json",
        {
            **record,
            "checkout": str(repo),
            "branch": branch,
            "revision": revision,
            "original_sha256": original,
            "patched_sha256": digest(driver),
            "patch_sha256": digest(patch),
            "script_sha256": digest(probe.__file__),
            "installer_sha256": digest(__file__),
        },
    )


def install(repo, folder, revision):
    verify_input(repo / probe.DRIVER, DRIVER_SHA)
    metadata = {"lab_script_sha256": digest(__file__), "role": "development only"}
    install_patch(repo, folder, revision, modified, metadata)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("repo", type=Path)
    cli.add_argument("folder", type=Path)
    cli.add_argument("--revision", required=True)
    args = cli.parse_args()
    install(args.repo.resolve(), args.folder.resolve(), args.revision)
