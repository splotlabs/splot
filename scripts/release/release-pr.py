#!/usr/bin/env python3
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Maintain the release-plz PR from a trusted checkout of main."""

import base64
import json
import os
from pathlib import Path
import subprocess
import tomllib


REPO = os.environ["GITHUB_REPOSITORY"]
REPO_URL = f"{os.environ['GITHUB_SERVER_URL']}/{REPO}"
RELEASE_FILES = {"Cargo.toml", "Cargo.lock", "CHANGELOG.md", "fuzz/Cargo.lock"}
FUZZ_LOCK = "fuzz/Cargo.lock"
LOCKFILES = ("Cargo.lock", FUZZ_LOCK)
BOOTSTRAP_TITLE = "chore: release v0.1.0"


def command(*args, stdin=None, env=None):
    return subprocess.check_output(args, input=stdin, env=env, text=True).strip()


def gh_api(endpoint, fields=None, *, method="POST"):
    if fields is None:
        return json.loads(command("gh", "api", endpoint))
    return json.loads(command("gh", "api", endpoint, "--method", method, "--input", "-",
                              stdin=json.dumps(fields)))


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def external_packages(lockfile):
    return sorted(
        (pkg["name"], pkg["version"], pkg["source"], pkg.get("checksum", ""))
        for pkg in tomllib.loads(lockfile)["package"]
        if "source" in pkg
    )


def update_fuzz_lock(base):
    subprocess.run(
        ["cargo", "update", "--workspace", "--manifest-path", "fuzz/Cargo.toml"], check=True
    )
    for path in LOCKFILES:
        old = command("git", "show", f"{base}:{path}")
        new = Path(path).read_text()
        require(external_packages(old) == external_packages(new), f"Restore the external packages in `{path}`.")


def changed_release_files(base):
    changed = set(command("git", "diff", "--name-only", base).splitlines())
    require(changed <= RELEASE_FILES, "Limit release PR changes to the version, lockfiles and changelog.")
    return changed


def commit_release_files(branch, title, head):
    additions = [
        {"path": path, "contents": base64.b64encode(Path(path).read_bytes()).decode()}
        for path in sorted(changed_release_files(head))
    ]
    fields = {
        "query": """mutation($input: CreateCommitOnBranchInput!) {
          createCommitOnBranch(input: $input) { commit { oid } }
        }""",
        "variables": {"input": {
            "branch": {"repositoryNameWithOwner": REPO, "branchName": branch},
            "message": {"headline": title},
            "expectedHeadOid": head,
            "fileChanges": {"additions": additions},
        }},
    }
    result = gh_api("graphql", fields)
    print(result["data"]["createCommitOnBranch"]["commit"]["oid"])


def release_prs(app_login):
    page_data = json.loads(command(
        "gh", "api", "--paginate", "--slurp", f"repos/{REPO}/pulls?state=open&per_page=100"
    ))
    candidates = [
        pr for page in page_data for pr in page if pr["head"]["ref"].startswith("release-plz-")
    ]
    require(len(candidates) <= 1, "Keep one open release PR on `main`.")
    for pr in candidates:
        require(pr["base"]["ref"] == "main"
                and pr["head"]["repo"] and pr["head"]["repo"]["full_name"] == REPO
                and pr["user"]["login"] == app_login,
                f"Check the source and author of release PR #{pr['number']}.")
    return candidates


def prepare_bootstrap(base):
    subprocess.run(["release-plz", "update", "--repo-url", REPO_URL], check=True)
    subprocess.run(["release-plz", "set-version", "0.1.0"], check=True)
    update_fuzz_lock(base)

    branch = f"release-plz-bootstrap-{os.environ['GITHUB_RUN_ID']}-{os.environ['GITHUB_RUN_ATTEMPT']}"
    gh_api(f"repos/{REPO}/git/refs", {"ref": f"refs/heads/{branch}", "sha": base})
    commit_release_files(branch, BOOTSTRAP_TITLE, base)
    pr = gh_api(f"repos/{REPO}/pulls", {
        "head": branch,
        "base": "main",
        "title": BOOTSTRAP_TITLE,
        "body": "Review the first product release and its notes in `CHANGELOG.md`.",
        "draft": True,
    })
    print(pr["html_url"])


def refresh_release_pr(base, app_login):
    os.environ["GIT_TOKEN"] = os.environ["GH_TOKEN"]
    subprocess.run(["release-plz", "update", "--repo-url", REPO_URL], check=True)
    if not changed_release_files(base):
        return
    update_fuzz_lock(base)

    expected = {path: Path(path).read_bytes() for path in changed_release_files(base)}
    command("git", "restore", "--source", base, "--", *sorted(RELEASE_FILES - {FUZZ_LOCK}))
    env = dict(os.environ, GIT_AUTHOR_NAME=app_login, GIT_COMMITTER_NAME=app_login,
               GIT_AUTHOR_EMAIL="release-plz@users.noreply.github.com",
               GIT_COMMITTER_EMAIL="release-plz@users.noreply.github.com")
    try:
        # Carry the validated standalone lockfile into the release-plz commit.
        result = json.loads(command("release-plz", "release-pr", "--allow-dirty", "--repo-url", REPO_URL,
                                    "-o", "json", env=env))
    finally:
        command("git", "restore", "--source", base, "--", FUZZ_LOCK)
    require(len(result["prs"]) == 1, "Find one release PR for the prepared version.")
    candidates = release_prs(app_login)
    require(len(candidates) == 1, "Find the new release PR on `main`.")
    pr = candidates[0]
    command("git", "fetch", "--no-tags", "origin", f"refs/heads/{pr['head']['ref']}")
    head = command("git", "rev-parse", "FETCH_HEAD")
    require(head == pr["head"]["sha"], "The release PR changed. Run the workflow again.")
    for path in sorted(expected.keys() - {"CHANGELOG.md"}):
        actual = subprocess.check_output(["git", "show", f"{head}:{path}"])
        require(actual == expected[path], f"Check `{path}` in the release PR against the prepared version.")
    body = (pr["body"] or "").rstrip() + "\n\n" + base_marker(base)
    gh_api(f"repos/{REPO}/pulls/{pr['number']}", {"body": body}, method="PATCH")
    print(pr["html_url"])


def base_marker(base):
    return f"<!-- splot-release-base: {base} -->"


def main():
    slug = os.environ["APP_SLUG"]
    require(slug and slug == os.environ["EXPECTED_APP_SLUG"], "Set `RELEASE_PLZ_APP_SLUG` to the release App slug.")
    require(not command("git", "status", "--porcelain"), "Use a clean checkout of `main`.")
    app_login = f"{slug}[bot]"
    candidates = release_prs(app_login)
    base = command("git", "rev-parse", "HEAD")
    if os.environ.get("BOOTSTRAP") == "true":
        if candidates:
            print(candidates[0]["html_url"])
        else:
            prepare_bootstrap(base)
        return

    if candidates and base_marker(base) in (candidates[0]["body"] or "").splitlines():
        print(candidates[0]["html_url"])
        return
    refresh_release_pr(base, app_login)


if __name__ == "__main__":
    main()
