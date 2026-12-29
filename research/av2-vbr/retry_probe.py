# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Capture final-pass attempts with the encoder's bounded public tracer, outside timing."""

import argparse
import difflib
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str((ROOT if (ROOT / "timing").is_dir() else ROOT.parent) / "timing"))
import instrument
from native import campaign, digest

START = """    encoder.start_decision_trace(crate::DecisionTraceRequest::new(0..32_768, 131_072, 64 << 20));
"""
END = """    {
        use crate::trace::FrameOutcome;
        use std::io::Write;
        let trace = encoder.take_decision_trace().ok_or("missing attempt trace")?;
        if frames_read > 32_768 || trace.status != crate::DecisionTraceStatus::Complete
            || trace.dropped_events != 0
        {
            return Err("attempt capture incomplete".into());
        }
        let file = std::fs::File::create_new("attempts.csv").map_err(|e| e.to_string())?;
        let mut file = std::io::BufWriter::new(file);
        writeln!(file, "coding,display,attempt,q,bits,packet,offset").map_err(|e| e.to_string())?;
        for event in trace.events {
            let crate::DecisionEvent::Frame(a) = event else {
                return Err("unexpected block event".into());
            };
            let (packet, offset) = match a.outcome {
                FrameOutcome::Committed(d) => (d.packet.to_string(), d.offset.to_string()),
                FrameOutcome::Recoded => (String::new(), String::new()),
            };
            writeln!(
                file, "{},{},{},{},{},{packet},{offset}",
                a.plan.frame_index, a.plan.display_index, a.attempt, a.qindex, a.bits,
            ).map_err(|e| e.to_string())?;
        }
        file.flush().map_err(|e| e.to_string())?;
    }
"""


def modified(source):
    start = "    let mut frames_read = 0u64;"
    end = "    let mut output = match writer {"
    if (
        source.count(start) != 1
        or source.count(end) != 1
        or source.index(start) >= source.index(end)
    ):
        raise ValueError("unrecognized Splot CLI")
    return source.replace(start, START + start).replace(end, END + end)


def install(repo, folder, revision):
    branch = instrument.verify_repo(repo, revision, False)
    driver = repo / instrument.DRIVER
    original = digest(driver)
    source = driver.read_text()
    result = modified(source)
    if folder.is_relative_to(repo):
        raise ValueError("use a separate records directory")
    folder.mkdir()
    patch = folder / "driver.patch"
    patch.write_text(
        "".join(
            difflib.unified_diff(
                source.splitlines(True),
                result.splitlines(True),
                "a/" + instrument.DRIVER,
                "b/" + instrument.DRIVER,
            )
        )
    )
    instrument.git(repo, "apply", "--check", str(patch))
    instrument.git(repo, "apply", str(patch))
    instrument.verify_repo(repo, revision, True)
    campaign.write_json(
        folder / "source.json",
        {
            "checkout": str(repo),
            "branch": branch,
            "revision": revision,
            "original_sha256": original,
            "patched_sha256": digest(driver),
            "patch_sha256": digest(patch),
            "script_sha256": digest(instrument.__file__),
            "attempt_probe_sha256": digest(__file__),
            "role": "retry observations only",
        },
    )


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("repo", type=Path)
    cli.add_argument("folder", type=Path)
    cli.add_argument("--revision", required=True)
    args = cli.parse_args()
    install(args.repo.resolve(), args.folder.resolve(), args.revision)
