# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Promote verified PR BD-rate base points onto main when the merged binary matches."""

import argparse
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile

CSV_HEADER = (
    "row,clip,side,point,frames,fps_num,fps_den,payload_bytes,coded_bits,"
    "kbps,error_pct,abs_error_pct,xpsnr_y,xpsnr_611,psnr_y,psnr_611"
)
MAX_BYTES = 2_000_000
PROTECTED_PATHS = frozenset(
    {
        ".github/workflows/ci.yml",
        "tests/conformance/aom-ctc.toml",
        "xtask/src/bd_rate.rs",
        "crates/splot-encode/src/xpsnr.rs",
        "crates/splot-cli/src/commands/xpsnr.rs",
        "scripts/ci_scope.py",
        "scripts/promote_bd_rate_points.py",
    }
)


def run_cmd(args: list[str], *, cwd: Path | None = None, env: dict[str, str] | None = None) -> bytes:
    proc = subprocess.run(args, cwd=cwd, env=env, capture_output=True, check=False)
    if proc.returncode != 0:
        detail = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"{' '.join(args)} failed ({proc.returncode}): {detail}")
    return proc.stdout


def changed_files(repo_root: Path) -> set[str]:
    run_cmd(["git", "rev-parse", "--verify", "HEAD^1"], cwd=repo_root)
    out = run_cmd(["git", "diff", "--name-only", "HEAD^1", "HEAD"], cwd=repo_root)
    return {line.strip() for line in out.decode("utf-8").splitlines() if line.strip()}


def find_merged_same_repo_pr(repo: str, sha: str) -> dict | None:
    raw = run_cmd(["gh", "api", f"repos/{repo}/commits/{sha}/pulls"])
    pulls = json.loads(raw.decode("utf-8"))
    for pr in pulls:
        if pr.get("merge_commit_sha") != sha:
            continue
        head_repo = ((pr.get("head") or {}).get("repo") or {}).get("full_name")
        if head_repo == repo:
            return pr
    return None


def find_artifact_id(repo: str, pr_head_sha: str, artifact_name: str) -> int | None:
    runs_raw = run_cmd(
        [
            "gh",
            "api",
            f"repos/{repo}/actions/workflows/ci.yml/runs"
            f"?event=pull_request&head_sha={pr_head_sha}&status=success&per_page=10",
        ]
    )
    runs = json.loads(runs_raw.decode("utf-8")).get("workflow_runs", [])
    for run in runs:
        run_id = run.get("id")
        if not run_id:
            continue
        arts_raw = run_cmd(
            [
                "gh",
                "api",
                f"repos/{repo}/actions/runs/{run_id}/artifacts?name={artifact_name}",
            ]
        )
        for artifact in json.loads(arts_raw.decode("utf-8")).get("artifacts", []):
            size = artifact.get("size_in_bytes", 0)
            if (
                artifact.get("name") == artifact_name
                and not artifact.get("expired", True)
                and 0 < size <= MAX_BYTES
            ):
                return int(artifact["id"])
    return None


def extract_base_points_csv(zip_bytes: bytes) -> str:
    if len(zip_bytes) > MAX_BYTES:
        raise ValueError(f"artifact archive exceeds {MAX_BYTES} bytes")
    with zipfile.ZipFile(io.BytesIO(zip_bytes)) as archive:
        names = archive.namelist()
        if names != ["base-points.csv"]:
            raise ValueError(f"unexpected archive entries: {names!r}")
        info = archive.getinfo("base-points.csv")
        if info.file_size <= 0 or info.file_size > MAX_BYTES:
            raise ValueError(f"unexpected CSV size: {info.file_size}")
        csv_text = archive.read(info).decode("utf-8")
    return csv_text


def validate_base_points_csv(csv_text: str, repo_root: Path, xtask: Path) -> None:
    lines = csv_text.splitlines()
    if not lines or lines[0] != CSV_HEADER:
        raise ValueError("missing or unexpected BD-rate CSV header")
    body = [line for line in lines[1:] if line]
    if not body:
        raise ValueError("BD-rate CSV contains no data rows")
    head_lines = []
    for line in body:
        fields = line.split(",")
        if len(fields) != 16 or fields[2] != "base":
            raise ValueError(f"invalid base point row: {line!r}")
        fields[2] = "head"
        head_lines.append(",".join(fields))

    with tempfile.TemporaryDirectory(prefix="validate-bd-rate-") as tmp:
        points_path = Path(tmp) / "points.csv"
        combined = "\n".join([CSV_HEADER, *body, *head_lines]) + "\n"
        points_path.write_text(combined, encoding="utf-8")
        env = os.environ.copy()
        env["CARGO_MANIFEST_DIR"] = str(repo_root / "xtask")
        env.pop("GITHUB_STEP_SUMMARY", None)
        run_cmd(
            [
                str(xtask),
                "bd-rate",
                "--base",
                "HEAD",
                "--points",
                tmp,
                "--report-only",
            ],
            cwd=repo_root,
            env=env,
        )


def promote(
    *,
    repo_root: Path,
    repo: str,
    sha: str,
    head_sha256: str,
    bd_hash: str,
    xtask: Path,
    output: Path,
) -> tuple[bool, str]:
    touched = changed_files(repo_root)
    blocked = sorted(touched & PROTECTED_PATHS)
    if blocked:
        return False, f"protected BD-rate files changed ({', '.join(blocked)})"

    pr = find_merged_same_repo_pr(repo, sha)
    if pr is None:
        return False, f"no merged same-repo PR found for {sha[:12]}"

    pr_head_sha = (pr.get("head") or {}).get("sha")
    if not pr_head_sha:
        return False, f"PR #{pr.get('number')} has no head SHA"

    artifact_name = f"head-bd-rate-points-{head_sha256}-{bd_hash}"
    artifact_id = find_artifact_id(repo, pr_head_sha, artifact_name)
    if artifact_id is None:
        return False, f"no matching artifact {artifact_name} on PR #{pr.get('number')}"

    zip_bytes = run_cmd(["gh", "api", f"repos/{repo}/actions/artifacts/{artifact_id}/zip"])
    csv_text = extract_base_points_csv(zip_bytes)
    validate_base_points_csv(csv_text, repo_root, xtask)

    output.parent.mkdir(parents=True, exist_ok=True)
    tmp_out = output.with_suffix(".csv.tmp")
    tmp_out.write_text(csv_text, encoding="utf-8")
    tmp_out.replace(output)
    return True, f"promoted verified points from PR #{pr.get('number')} artifact {artifact_id}"


def write_github_output(promoted: bool) -> None:
    out_path = os.environ.get("GITHUB_OUTPUT")
    if not out_path:
        return
    with Path(out_path).open("a", encoding="utf-8") as fh:
        fh.write(f"promoted={'true' if promoted else 'false'}\n")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--sha", required=True)
    parser.add_argument("--head-sha256", required=True)
    parser.add_argument("--bd-hash", required=True)
    parser.add_argument("--xtask", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    try:
        ok, reason = promote(
            repo_root=repo_root,
            repo=args.repo,
            sha=args.sha,
            head_sha256=args.head_sha256,
            bd_hash=args.bd_hash,
            xtask=args.xtask.resolve(),
            output=args.output,
        )
    except Exception as exc:  # noqa: BLE001 — fallback cleanly to running bd-rate on main
        ok, reason = False, f"fallback after error: {exc}"
        if args.output.exists():
            args.output.unlink()

    print(f"BD-rate point promotion: {'ok' if ok else 'skipped'} ({reason})")
    write_github_output(ok)
    return 0


if __name__ == "__main__":
    sys.exit(main())
