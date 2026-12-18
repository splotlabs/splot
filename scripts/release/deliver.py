# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import time
import tomllib
import zipfile


ARCHIVES = {
    "x86_64-unknown-linux-gnu": (".tar.gz", "x86-64-v3"),
    "aarch64-apple-darwin": (".tar.gz", "arm64"),
    "x86_64-pc-windows-msvc": (".zip", "x86-64-v3"),
}
VERSION = r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
WORKFLOW = ".github/workflows/release-delivery.yml"
MAIN_CHECKS = ("ci.yml", "portable-x86.yml", "zizmor.yml")


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def repo():
    return os.environ["GITHUB_REPOSITORY"]


def api(endpoint, *args, paginate=False):
    options = ["--paginate", "--slurp"] if paginate else []
    output = subprocess.check_output(
        ["gh", "api", *options, f"repos/{repo()}/{endpoint}", *args], text=True
    )
    return json.loads(output) if output else None


def output(key, value):
    with open(os.environ["GITHUB_OUTPUT"], "a") as file:
        print(f"{key}={value}", file=file)


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def version_at(ref):
    manifest = tomllib.loads(git("show", f"{ref}:Cargo.toml"))
    return manifest["workspace"]["package"]["version"]


def release_notes(changelog, version):
    sections = re.split(r"(?m)^## ", changelog)
    literal = re.escape(version)
    heading = re.compile(rf"(?:\[{literal}\](?:\([^\n]*?\))?|{literal})(?:\s|$)")
    matches = [
        section.strip()
        for section in sections[1:]
        if heading.match(section.split("\n", 1)[0])
    ]
    require(
        len(matches) == 1 and "\n" in matches[0],
        f"Add one nonempty changelog section for {version}.",
    )
    return "## " + matches[0]


def check_parser_bootstrap(sha, package):
    # With git_only disabled for initial tag lookup, release-plz skips the parser
    # only if Cargo forbids registry publication.
    require(
        package.keys() == {"name", "git_only"}
        and package["name"] == "splot-parser"
        and package["git_only"] is False,
        "Keep git_only enabled for each package.",
    )
    root = tomllib.loads(git("show", f"{sha}:Cargo.toml"))["workspace"]
    parser = tomllib.loads(git("show", f"{sha}:crates/splot-parser/Cargo.toml"))["package"]
    require(
        root["package"]["version"] == "0.10.0"
        and "crates/splot-parser" in root["members"]
        and root["package"].get("publish") is False
        and parser["name"] == "splot-parser"
        and parser.get("publish") == {"workspace": True}
        and parser.get("version") == {"workspace": True},
        "The v0.10.0 parser must inherit the workspace version and publish = false.",
    )


def check_release_config(sha):
    config = tomllib.loads(git("show", f"{sha}:release-plz.toml"))
    workspace = config["workspace"]
    require(
        workspace.get("git_only") is True
        and workspace.get("git_release_enable") is False
        and workspace.get("git_tag_enable") is False
        and workspace.get("release_always") is False
        and workspace.get("git_tag_name") == "v{{ version }}",
        "Set release-plz to create tags only for release PRs.",
    )
    tagged = []
    for package in config.get("package", []):
        require(
            package.get("git_release_enable", False) is False,
            "Disable package GitHub Releases in release-plz.",
        )
        if package.get("git_only", True) is not True:
            check_parser_bootstrap(sha, package)
        if package.get("git_tag_enable"):
            require(
                package.get("git_tag_name", workspace["git_tag_name"]) == workspace["git_tag_name"],
                "Use the common product tag for splot-cli.",
            )
            tagged.append(package["name"])
    require(tagged == ["splot-cli"], "Enable tag creation only for splot-cli.")


def find_candidate():
    requested_tag = os.environ.get("RELEASE_TAG", "")
    pr_number = os.environ.get("RELEASE_PR", "")
    author = os.environ["RELEASE_APP_SLUG"] + "[bot]"
    sha = os.environ["GITHUB_SHA"]

    def is_release_pr(pr):
        return (
            pr["user"]["login"] == author
            and (pr["head"]["repo"] or {}).get("full_name") == repo()
            and pr["head"]["ref"].startswith("release-plz-")
            and pr["base"]["repo"]["full_name"] == repo()
            and pr["base"]["ref"] == "main"
            and pr["merged_at"]
        )

    manual = os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch"
    create = not manual or os.environ.get("CREATE_MISSING_TAG") == "true"
    if manual:
        require(re.fullmatch(r"[1-9][0-9]*", pr_number), "Enter the merged release PR number.")
        require(re.fullmatch(f"v{VERSION}", requested_tag), "Enter a stable tag.")
        pr = api(f"pulls/{pr_number}")
        require(is_release_pr(pr), "Select a merged release PR from the configured App.")
        sha = pr["merge_commit_sha"]
    else:
        if not git("show", "-s", "--format=%P", sha) or version_at(sha) == version_at(f"{sha}^"):
            print("This main commit does not change the product version.")
            return
        # The push event can arrive before GitHub associates the merge SHA with its PR.
        for attempt in range(6):
            matches = [
                pr for page in api(f"commits/{sha}/pulls", paginate=True) for pr in page
                if is_release_pr(pr) and pr["merge_commit_sha"] == sha
            ]
            if matches or attempt == 5:
                break
            time.sleep(10)
        require(len(matches) == 1, "Change the product version through a release PR from the configured App.")
        pr = api(f"pulls/{matches[0]['number']}")
        require(
            is_release_pr(pr) and pr["merge_commit_sha"] == sha,
            "The release PR does not match the main commit.",
        )

    require(
        (pr["merged_by"] or {}).get("type") == "User",
        "A maintainer must merge the release PR.",
    )
    head = pr["head"]["sha"]
    require(re.fullmatch(r"[a-f0-9]{40}", sha), "The merge SHA is invalid.")
    require(re.fullmatch(r"[a-f0-9]{40}", head), "The release PR head SHA is invalid.")
    require(
        subprocess.run(["git", "merge-base", "--is-ancestor", sha, "origin/main"]).returncode == 0,
        "The merge SHA must be on main.",
    )
    require(
        git("show", "-s", "--format=%P", sha).count(" ") == 0
        and sha != head,
        "Squash-merge the release PR.",
    )

    version = version_at(sha)
    previous = version_at(f"{sha}^")
    require(version != "0.0.0" and re.fullmatch(VERSION, version), "Use a stable product version.")
    require(
        re.fullmatch(VERSION, previous) and version_key(version) > version_key(previous)
        and (previous != "0.0.0" or version == "0.1.0"),
        "Increase the product version. Use 0.1.0 for the first release.",
    )
    tag = f"v{version}"
    if requested_tag:
        require(requested_tag == tag, "The tag does not match the merged product version.")
        if create:
            require(version_at("origin/main") == version, "Recover only the current product version.")
            check_missing_tag(tag)
        else:
            check_tag(tag, sha)
    check_release_config(sha)

    reviewed = api(f"contents/CHANGELOG.md?ref={head}")
    reviewed_notes = release_notes(base64.b64decode(reviewed["content"]).decode(), version)
    require(
        release_notes(git("show", f"{sha}:CHANGELOG.md"), version) == reviewed_notes,
        "The merged release notes differ from the notes in the release PR.",
    )
    if not create and verify_public_release(tag, sha, pr["number"]):
        return
    check_ci(sha, pr, wait=True)
    output("create_tag", "true" if create else "false")
    for key, value in {"sha": sha, "tag": tag, "version": version, "pr": pr["number"]}.items():
        output(key, value)


def check_ci(sha, pr, *, wait):
    commit_checks = [
        (workflow, "push", sha, "main")
        for workflow in MAIN_CHECKS
    ] + [
        (workflow, "pull_request", pr["head"]["sha"], pr["head"]["ref"])
        for workflow in (*MAIN_CHECKS, "pr-title.yml")
    ]
    deadline = time.monotonic() + 70 * 60
    while True:
        pending = []
        passed = []
        for workflow, event, commit, branch in commit_checks:
            pages = api(
                f"actions/workflows/{workflow}/runs?event={event}&head_sha={commit}",
                paginate=True,
            )
            # GitHub assigns increasing run numbers within a workflow. A rerun keeps its number.
            run = max(
                (
                    run for page in pages for run in page["workflow_runs"]
                    if run["head_sha"] == commit and run["head_branch"] == branch
                    and (run["head_repository"] or {}).get("full_name") == repo()
                ),
                key=lambda run: run["run_number"],
                default=None,
            )
            if run is None or run["status"] != "completed":
                pending.append((workflow, event, commit, branch))
                continue
            require(run["conclusion"] == "success", f"CI failed. Check {run['html_url']}.")
            passed.append((commit, run["html_url"]))
        if not pending:
            for commit, url in passed:
                print(f"CI passed for {commit}. {url}", flush=True)
            return
        require(wait and time.monotonic() < deadline, f"CI did not finish for {pending}.")
        print(f"Wait for CI. Checks remaining: {len(pending)}.", flush=True)
        time.sleep(30)


def tags():
    return {
        tag["name"]: tag["commit"]["sha"]
        for page in api("tags?per_page=100", paginate=True)
        for tag in page
        if re.fullmatch(f"v{VERSION}", tag["name"])
    }


def check_tag(tag, sha, *, just_created=False):
    # GitHub can acknowledge tag creation before its tag list includes the new ref.
    for attempt in range(6 if just_created else 1):
        if attempt:
            print(f"Wait for GitHub to list {tag}.", flush=True)
            time.sleep(10)
        targets = tags()
        if tag in targets:
            require(targets[tag] == sha, f"Tag {tag} resolves to {targets[tag]}. Expected {sha}.")
            return
    raise SystemExit(f"GitHub did not list {tag}. It must resolve to {sha}. Check the tag before recovery.")


def version_key(version):
    return tuple(int(part) for part in version.split("."))


def releases():
    return [release for page in api("releases?per_page=100", paginate=True) for release in page]


def check_order(tag, existing_releases, *, preparing=False):
    public = {release["tag_name"] for release in existing_releases if not release["draft"]}
    stable = {
        release["tag_name"]: release for release in existing_releases
        if not release["draft"] and not release["prerelease"]
    }
    tag_targets = tags()
    superseded = set()
    for entry in os.environ.get("RELEASE_SUPERSEDED_TAGS", "").split():
        name, _, sha = entry.partition("=")
        require(
            tag_targets.get(name) == sha and name not in public,
            "Specify each superseded unpublished tag as vX.Y.Z=SHA with its full Git SHA.",
        )
        superseded.add(name)
    if preparing and tag not in stable and tag not in superseded:
        print(f"Complete the delivery of {tag} before preparing another release PR.")
        return False
    if not preparing:
        require(tag not in superseded, f"Tag {tag} is superseded. Its delivery cannot continue.")
    version = version_key(tag[1:])
    for other, sha in tag_targets.items():
        predecessor = version_key(other[1:]) < version or (preparing and other == tag)
        if predecessor:
            require(other in stable or other in superseded, f"Complete the delivery of {other} before {tag}.")
            if other in stable:
                check_predecessor(other, sha, stable[other])
        elif other != tag:
            require(other not in stable, f"A newer stable release already exists at {other}.")
    return True


def check_missing_tag(tag):
    require(tag not in tags(), f"Tag {tag} already exists. Use the manual recovery workflow.")
    existing = releases()
    require(find_release(tag, existing) is None, f"A GitHub Release already exists for {tag}.")
    return existing


def create_tag(tag, sha):
    if os.environ["CREATE_TAG"] != "true":
        check_tag(tag, sha)
        return
    manual = os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch"
    directory = "tag-source" if manual else "."
    require(git("-C", directory, "rev-parse", "HEAD") == sha, "Check out the verified merge SHA.")
    if manual:
        require(version_at("origin/main") == tag[1:], "Recover only the current product version.")
    check_order(tag, check_missing_tag(tag))
    result = subprocess.check_output(
        [
            os.environ["RELEASE_PLZ"], "release", "--repo-url",
            f"https://github.com/{repo()}", "-o", "json",
        ],
        cwd=directory,
        text=True,
    )
    entries = (json.loads(result) or {}).get("releases", []) if result.strip() else []
    product = [entry for entry in entries if entry["package_name"] == "splot-cli"]
    require(
        len(product) == 1 and product[0]["version"] == tag[1:] and product[0]["tag"] == tag,
        "release-plz did not report the expected splot-cli release.",
    )
    require(
        all(entry["tag"] == tag and entry["version"] == tag[1:] for entry in entries),
        "The release-plz output contains a different product tag or version.",
    )
    check_tag(tag, sha, just_created=True)


def archive_names():
    return tuple(f"splot-{target}{extension}" for target, (extension, _) in ARCHIVES.items())


def bundle_names():
    return tuple(name for archive in archive_names() for name in (archive, f"{archive}.sha256"))


def checksum_bytes(name, archive_digest):
    return f"{archive_digest.removeprefix('sha256:')}  {name}\n".encode("ascii")


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def find_artifact(sha):
    name = f"splot-release-platforms-{sha}"
    items = [
        item for page in api(f"actions/artifacts?name={name}&per_page=100", paginate=True)
        for item in page["artifacts"] if item["name"] == name and not item["expired"]
    ]
    for item in sorted(items, key=lambda item: item["id"]):
        run = api(f"actions/runs/{item['workflow_run']['id']}")
        if (
            run["event"] not in ("push", "workflow_dispatch")
            or run["path"] != WORKFLOW
            or run["head_branch"] != "main"
            or (run["head_repository"] or {}).get("full_name") != repo()
        ):
            continue
        print(f"Use retained Actions artifact {item['id']}.")
        output("artifact-id", item["id"])
        output("run-id", run["id"])
        return


def asset_checksums(tag, sha, directory):
    require(directory.is_dir(), "Restore the verified bundle before continuing.")
    files = list(directory.iterdir())
    require(
        {file.name for file in files} == set(bundle_names()) and all(file.is_file() for file in files),
        "Provide exactly the three platform archives and their checksum files.",
    )
    expected = {}
    for target, (extension, cpu) in ARCHIVES.items():
        archive = f"splot-{target}{extension}"
        archive_path = directory / archive
        sidecar_path = directory / f"{archive}.sha256"
        checksum = "sha256:" + digest(archive_path)
        require(
            sidecar_path.read_bytes() == checksum_bytes(archive, checksum),
            f"The checksum file for {archive} differs from the archive checksum.",
        )
        member = f"splot-{tag[1:]}-{target}/BUILD-METADATA.json"
        try:
            if extension == ".zip":
                with zipfile.ZipFile(archive_path) as bundle, bundle.open(member) as file:
                    metadata = json.load(file)
            else:
                with tarfile.open(archive_path, "r:gz") as bundle:
                    entry = bundle.getmember(member)
                    require(entry.isfile(), f"Use a regular build metadata file in {archive}.")
                    with bundle.extractfile(entry) as file:
                        metadata = json.load(file)
        except (KeyError, OSError, ValueError, tarfile.TarError, zipfile.BadZipFile) as error:
            raise SystemExit(f"Cannot read build metadata from {archive}.") from error
        require(
            isinstance(metadata, dict) and metadata.get("version") == tag[1:]
            and metadata.get("source_sha") == sha and metadata.get("target") == target
            and metadata.get("cpu_baseline") == cpu,
            f"The build metadata in {archive} differs from the release candidate.",
        )
        expected[archive] = (checksum, archive_path.stat().st_size)
        expected[sidecar_path.name] = ("sha256:" + digest(sidecar_path), sidecar_path.stat().st_size)
    return expected


def check_assets(assets, expected, *, draft):
    uploaded = set()
    starters = {}
    seen = set()
    for asset in assets:
        name = asset["name"]
        require(name in expected and name not in seen, f"Unexpected release asset {name}.")
        seen.add(name)
        if draft and asset["state"] == "starter" and asset["size"] == 0:
            starters[name] = asset["id"]
            continue
        require(
            asset["state"] == "uploaded"
            and (asset["digest"], asset["size"]) == expected[name],
            f"Release asset {name} has a different checksum or size.",
        )
        uploaded.add(name)
    return uploaded, starters


def release_assets(release_id, expected, *, draft):
    pages = api(f"releases/{release_id}/assets?per_page=100", paginate=True)
    return check_assets((asset for page in pages for asset in page), expected, draft=draft)


def find_release(tag, existing):
    matches = [release for release in existing if release["tag_name"] == tag]
    require(len(matches) <= 1, f"Multiple GitHub Releases exist for {tag}.")
    return matches[0] if matches else None


def notes_and_identity(tag, sha, pr_number):
    notes = release_notes(git("show", f"{sha}:CHANGELOG.md"), tag[1:])
    return notes + f"\n\n<!-- splot-release source={sha} pr={pr_number} -->"


def recorded_assets(tag, identity, release):
    prefix = identity + "\n<!-- splot-assets "
    body = release["body"] or ""
    # The tag and the body identify the source. GitHub ignores target_commitish for an existing tag.
    require(
        body.startswith(prefix) and body.endswith(" -->")
        and release["name"] == tag and not release["prerelease"]
        and release["author"]["login"] == "github-actions[bot]",
        f"The existing release for {tag} has different provenance or notes.",
    )
    try:
        assets = json.loads(body[len(prefix):-4])
    except ValueError:
        raise SystemExit(f"The existing release for {tag} has invalid asset records.") from None
    names = bundle_names()
    legacy = "splot-0.1.0-x86_64-unknown-linux-gnu.tar.gz"
    if tag == "v0.1.0" and not release["draft"] and isinstance(assets, dict) and legacy in assets:
        names = (legacy, f"{legacy}.sha256")
    require(
        isinstance(assets, dict) and assets.keys() == set(names)
        and all(
            isinstance(record, list) and len(record) == 2
            and isinstance(record[0], str) and re.fullmatch(r"sha256:[a-f0-9]{64}", record[0])
            and type(record[1]) is int and record[1] > 0
            for record in assets.values()
        ),
        f"The existing release for {tag} has invalid asset records.",
    )
    return {name: tuple(record) for name, record in assets.items()}


def check_predecessor(tag, sha, release):
    identity, _, _ = (release["body"] or "").rpartition("\n<!-- splot-assets ")
    require(
        re.search(rf"\n\n<!-- splot-release source={sha} pr=[1-9][0-9]* -->$", identity),
        f"The public release for {tag} has different provenance.",
    )
    expected = recorded_assets(tag, identity, release)
    uploaded, _ = check_assets(release["assets"], expected, draft=False)
    require(uploaded == expected.keys(), f"The public release for {tag} is incomplete.")


def asset_record(identity, expected):
    return identity + "\n<!-- splot-assets " + json.dumps(expected, sort_keys=True) + " -->"


def verify_public_release(tag, sha, pr_number):
    existing = releases()
    release = find_release(tag, existing)
    if release is None or release["draft"]:
        return False
    check_tag(tag, sha)
    expected = recorded_assets(tag, notes_and_identity(tag, sha, pr_number), release)
    uploaded, _ = release_assets(release["id"], expected, draft=False)
    require(uploaded == expected.keys(), f"The public release for {tag} is incomplete.")
    newer = any(
        not other["draft"] and not other["prerelease"]
        and re.fullmatch(f"v{VERSION}", other["tag_name"])
        and version_key(other["tag_name"][1:]) > version_key(tag[1:])
        for other in existing
    )
    if not newer:
        require(api("releases/latest")["id"] == release["id"], f"GitHub must list {tag} as the latest release.")
    print(f"Verified the public release for {tag}.")
    return True


def find_draft_archive(tag, sha, pr_number):
    check_tag(tag, sha)
    release = find_release(tag, releases())
    if release is None:
        return
    require(release["draft"], f"Verify the public release for {tag} with manual recovery.")
    expected = recorded_assets(tag, notes_and_identity(tag, sha, pr_number), release)
    uploaded, _ = release_assets(release["id"], expected, draft=True)
    if set(archive_names()) <= uploaded:
        output("available", "true")


def publish(tag, sha, pr_number, directory):
    check_tag(tag, sha)
    if verify_public_release(tag, sha, pr_number):
        return
    existing = releases()
    release = find_release(tag, existing)
    identity = notes_and_identity(tag, sha, pr_number)
    check_order(tag, existing)
    check_ci(sha, api(f"pulls/{pr_number}"), wait=False)
    qualified = None
    if release is None:
        qualified = asset_checksums(tag, sha, directory)
        expected = qualified
        body = asset_record(identity, expected)
        release = api(
            "releases", "--method", "POST", "-f", f"tag_name={tag}",
            "-f", f"name={tag}", "-f", f"body={body}",
            "-F", "draft=true", "-F", "prerelease=false", "-f", "make_latest=false",
        )
        require(release["tag_name"] == tag and release["draft"], f"Check the draft for {tag}.")
        check_tag(tag, sha)
    else:
        require(release["draft"], f"Verify the public release for {tag} with manual recovery.")
        expected = recorded_assets(tag, identity, release)

    release_id = release["id"]
    uploaded, starters = release_assets(release_id, expected, draft=True)
    missing = expected.keys() - uploaded
    if missing.intersection(archive_names()):
        if qualified is None:
            qualified = asset_checksums(tag, sha, directory)
        if qualified != expected:
            require(
                not uploaded and os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch",
                "The bundle differs from the records in the draft.",
            )
            print("Record the rebuilt bundle. The matching draft has no completed assets.")
            expected = qualified
            api(
                f"releases/{release_id}", "--method", "PATCH",
                "-f", f"body={asset_record(identity, expected)}",
            )
    elif missing:
        # The verified archives already exist on GitHub. Their digests define the checksum files.
        directory.mkdir(parents=True, exist_ok=True)
        for name in missing:
            archive = name.removesuffix(".sha256")
            checksum = checksum_bytes(archive, expected[archive][0])
            require(
                ("sha256:" + hashlib.sha256(checksum).hexdigest(), len(checksum)) == expected[name],
                f"The checksum file {name} differs from the record in the draft.",
            )
            (directory / name).write_bytes(checksum)
    for name in bundle_names():
        if name not in missing:
            continue
        if name in starters:
            # GitHub can leave a zero-byte starter asset after an upload error.
            api(f"releases/assets/{starters[name]}", "--method", "DELETE")
        upload_url = f"https://uploads.github.com/repos/{repo()}/releases/{release_id}/assets"
        subprocess.run(
            ["gh", "api", f"{upload_url}?name={name}", "--method", "POST",
             "-H", "Content-Type: application/octet-stream", "--input", str(directory / name)],
            check=True,
        )
    uploaded, _ = release_assets(release_id, expected, draft=False)
    require(uploaded == expected.keys(), "Upload all six release assets before publication.")
    check_tag(tag, sha)
    public = api(
        f"releases/{release_id}", "--method", "PATCH", "-F", "draft=false",
        "-F", "prerelease=false", "-f", "make_latest=true",
    )
    require(
        public["tag_name"] == tag and not public["draft"] and not public["prerelease"],
        f"Check the publication status of {tag}.",
    )
    require(verify_public_release(tag, sha, pr_number), f"Check the public release for {tag}.")
    print(f"Published {tag}.")


def main():
    parser = argparse.ArgumentParser(description="Deliver a verified Splot release.")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("candidate")
    for command in ("upkeep", "tag", "artifact", "verify-artifact", "draft", "publish"):
        subparser = commands.add_parser(command)
        if command != "artifact":
            subparser.add_argument("tag")
        if command != "upkeep":
            subparser.add_argument("sha")
        if command in ("draft", "publish"):
            subparser.add_argument("pr")
        if command in ("verify-artifact", "publish"):
            subparser.add_argument("directory", type=Path)
    args = parser.parse_args()
    if args.command == "candidate":
        find_candidate()
        return
    if args.command != "artifact":
        require(re.fullmatch(f"v{VERSION}", args.tag), "Enter a stable release tag.")
    if args.command == "upkeep":
        if check_order(args.tag, releases(), preparing=True):
            output("run", "true")
        return
    require(re.fullmatch(r"[a-f0-9]{40}", args.sha), "Enter the full merge SHA.")
    if args.command == "artifact":
        find_artifact(args.sha)
    elif args.command == "verify-artifact":
        asset_checksums(args.tag, args.sha, args.directory)
        print(f"Verified all three platform bundles for {args.tag}.")
    elif args.command == "tag":
        create_tag(args.tag, args.sha)
    else:
        require(re.fullmatch(r"[1-9][0-9]*", args.pr), "Enter the release PR number.")
        if args.command == "draft":
            find_draft_archive(args.tag, args.sha, args.pr)
        else:
            publish(args.tag, args.sha, args.pr, args.directory)


if __name__ == "__main__":
    main()
