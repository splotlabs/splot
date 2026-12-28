# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Build provenance and an offline-only Splot driver probe in a separate workspace."""

import argparse
import difflib
import re
import subprocess
from pathlib import Path

from native import campaign, digest, load, verify_input

DRIVER = "crates/splot-encode/src/cli_driver.rs"
CAP = 65_536
START = """    let trace_origin = std::time::Instant::now();
    let trace_epoch = trace_epoch_ns()?;
    let mut trace_analysis = None;
    const TRACE_CAP: usize = 65_536;
    let mut trace_packets = Vec::with_capacity(TRACE_CAP);
"""
SPLIT = """    let trace_split = trace_analysis.map(|analysis| {
        let split = trace_origin.elapsed().as_nanos();
        let cpu = trace_cpu();
        (analysis, split, cpu, trace_origin.elapsed().as_nanos())
    });
"""
PACKET = """        let at = trace_origin.elapsed().as_nanos();
        if trace_packets.len() == TRACE_CAP {
            return Err("diagnostic packet cap exceeded".to_owned());
        }
        trace_packets.push((at, packet.pts, packet.data.len()));
"""
END = r"""    })?;
    let trace_published = trace_origin.elapsed().as_nanos();
    let trace_end_epoch = trace_epoch_ns()?;
    let trace_cpu_end = trace_cpu();
    let backend = encoder.backend().map_or("scalar", |b| b.name());
    (|| -> io::Result<()> {
        let mut out = BufWriter::new(File::create_new("latency.csv")?);
        writeln!(out, "event,at_ns,value,pts,bytes")?;
        writeln!(out, "start,0,{trace_epoch},,")?;
        if let Some(((analysis, frames), split, cpu, resume)) = trace_split {
            writeln!(out, "analysis,{analysis},{frames},,")?;
            writeln!(out, "split,{split},{cpu},,")?;
            writeln!(out, "resume,{resume},,,")?;
        }
        for (at, pts, len) in trace_packets {
            writeln!(out, "packet,{at},,{pts},{len}")?;
        }
        writeln!(out, "flush,{trace_flush},{frames_read},,")?;
        writeln!(out, "drained,{trace_drained},,,")?;
        writeln!(out, "writer,{trace_writer},,,")?;
        writeln!(out, "publish,{trace_published},{trace_end_epoch},,")?;
        writeln!(out, "cpu,{trace_published},{trace_cpu_end},,")?;
        writeln!(out, "backend,{trace_published},{backend},,")?;
        out.flush()
    })().map_err(|e| e.to_string())
}

fn trace_epoch_ns() -> Result<u128, String> {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos()).map_err(|e| e.to_string())
}

fn trace_cpu() -> String {
    #[cfg(target_os = "linux")]
    let sample = fs::read_to_string("/proc/self/stat").ok().and_then(|line| {
        let (_, tail) = line.rsplit_once(") ")?;
        let mut fields = tail.split_ascii_whitespace();
        let user = fields.nth(11)?.parse::<u64>().ok()?;
        let sys = fields.next()?.parse::<u64>().ok()?;
        user.checked_add(sys).map(|t| format!("ticks={t}"))
    });
    #[cfg(target_os = "macos")]
    let sample = std::process::Command::new("/bin/ps")
        .args(["-p", &std::process::id().to_string(), "-o", "time="])
        .output().ok().filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|time| format!("ps={}", time.trim()));
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let sample: Option<String> = None;
    sample.unwrap_or_else(|| "unavailable".to_owned())
}

fn first_pass("""


def patch_driver(source):
    if "trace_epoch_ns" in source:
        raise ValueError("driver already instrumented")
    anchors = [
        ("    let denoise_active = req.denoise_noise_level", START),
        ("    let mut encoder = ctx(Encoder::new(", SPLIT),
        ("        on_event(EncodeEvent::Packet(packet));", PACKET),
        ("    encoder.flush().map_err(|e| e.to_string())?;", "flush"),
        ("    let mut output = match writer {", "drained"),
        ("    ctx(pending.publish(output.get_mut()), || {", "writer"),
    ]
    match = list(
        re.finditer(
            r"^        (setup|config)\.first_pass = first_pass\(.*\)\?;$", source, re.MULTILINE
        )
    )
    if len(match) != 1:
        raise ValueError("expected one successful first-pass assignment")
    analysis = match[0]
    if not (source.index(anchors[0][0]) < analysis.start() < source.index(anchors[1][0])):
        raise ValueError("unexpected analysis position")
    source = source.replace(
        analysis[0],
        analysis[0]
        + "\n        trace_analysis = Some((trace_origin.elapsed().as_nanos(), "
        + analysis[1]
        + ".first_pass.len()));",
    )
    position = -1
    for anchor, code in anchors:
        if source.count(anchor) != 1 or source.index(anchor) <= position:
            raise ValueError(f"missing, repeated or reordered driver anchor {anchor!r}")
        if code in ("flush", "drained", "writer"):
            code = f"    let trace_{code} = trace_origin.elapsed().as_nanos();\n"
        source = source.replace(anchor, code + anchor)
        position = source.index(anchor)
    finish = "    })\n}\n\nfn first_pass("
    if source.count(finish) != 1 or source.index(finish) <= position:
        raise ValueError("unexpected final output publication")
    return source.replace(finish, END)


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], text=True).rstrip()


def verify_repo(repo, revision, patched):
    branch = git(repo, "branch", "--show-current")
    if (
        Path(git(repo, "rev-parse", "--show-toplevel")) != repo
        or not branch.startswith("experiment/latency-")
        or git(repo, "rev-parse", "HEAD") != revision
        or any(
            line[:1] != " " for line in git(repo, "submodule", "status", "--recursive").splitlines()
        )
    ):
        raise ValueError(
            "use a dedicated recursive workspace, experiment/latency-* branch and exact revision"
        )
    if git(repo, "status", "--porcelain") != (f" M {DRIVER}" if patched else ""):
        raise ValueError("unexpected local changes in probe checkout")
    return branch


def install(repo, folder, revision):
    branch = verify_repo(repo, revision, False)
    source = (repo / DRIVER).read_text()
    modified = patch_driver(source)
    if folder.is_relative_to(repo):
        raise ValueError("keep probe provenance outside the source checkout")
    folder.mkdir()
    patch = folder / "driver.patch"
    patch.write_text(
        "".join(
            difflib.unified_diff(
                source.splitlines(True), modified.splitlines(True), "a/" + DRIVER, "b/" + DRIVER
            )
        )
    )
    original = digest(repo / DRIVER)
    git(repo, "apply", "--check", str(patch))
    git(repo, "apply", str(patch))
    verify_repo(repo, revision, True)
    campaign.write_json(
        folder / "source.json",
        {
            "checkout": str(repo),
            "branch": branch,
            "revision": revision,
            "original_sha256": original,
            "patched_sha256": digest(repo / DRIVER),
            "patch_sha256": digest(patch),
            "script_sha256": digest(__file__),
        },
    )


def bind(folder, baseline, probe, command):
    source = load(folder / "source.json")
    repo = Path(source["checkout"])
    if verify_repo(repo, source["revision"], True) != source["branch"]:
        raise ValueError("probe branch changed")
    verify_input(repo / DRIVER, source["patched_sha256"])
    verify_input(folder / "driver.patch", source["patch_sha256"])
    verify_input(__file__, source["script_sha256"])
    binary = campaign.tool(probe)
    sha = digest(binary)
    untraced = digest(campaign.tool(baseline))
    if sha == untraced or not command.strip() or (folder / "binding.json").exists():
        raise ValueError("identical binaries, missing build command or stale binding")
    campaign.write_json(
        folder / "binding.json",
        {
            "revision": source["revision"],
            "exe_sha256": untraced,
            "instrumented_exe_sha256": sha,
            "probe": binary,
            "source_sha256": digest(folder / "source.json"),
            "build_command": command,
            "rustc": subprocess.check_output(["rustc", "-Vv"], text=True, cwd=repo).strip(),
        },
    )


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    sub = cli.add_subparsers(dest="mode", required=True)
    patch = sub.add_parser("patch")
    patch.add_argument("checkout", type=Path)
    patch.add_argument("output", type=Path)
    patch.add_argument("--revision", required=True)
    link = sub.add_parser("bind")
    link.add_argument("output", type=Path)
    link.add_argument("--baseline", required=True)
    link.add_argument("--probe", required=True)
    link.add_argument("--build-command", required=True)
    args = cli.parse_args()
    if args.mode == "patch":
        install(args.checkout.resolve(), args.output.resolve(), args.revision)
    else:
        bind(args.output.resolve(), args.baseline, args.probe, args.build_command)
