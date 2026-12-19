# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import base64
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import deliver


TAG = "v0.1.1"
SHA = "a" * 40
NAMES = deliver.bundle_names()
ARCHIVE_DIGEST = "b" * 64
SIDECARS = {
    f"{name}.sha256": f"{ARCHIVE_DIGEST}  {name}\n".encode() for name in NAMES[::2]
}
EXPECTED = {name: ("sha256:" + ARCHIVE_DIGEST, 10) for name in NAMES[::2]} | {
    name: ("sha256:" + hashlib.sha256(data).hexdigest(), len(data)) for name, data in SIDECARS.items()
}
NOTES = "## [0.1.1](https://example.test/releases/v0.1.1) - 2026-12-03\n\n- Release notes."


class ReleaseWorkflowTest(unittest.TestCase):
    def test_release_app_key_comes_from_the_called_jobs_environment(self):
        workflows = Path(__file__).resolve().parents[2] / ".github" / "workflows"
        proposal = (workflows / "release-pr.yml").read_text()
        delivery = (workflows / "release-delivery.yml").read_text()
        self.assertIn(
            "  workflow_call:\n    secrets:\n"
            "      RELEASE_PLZ_APP_PRIVATE_KEY:\n        required: true\n",
            proposal,
        )
        self.assertIn("  workflow_dispatch:", proposal)
        self.assertIn(
            "if: github.repository == 'splotlabs/splot' && github.ref == 'refs/heads/main'",
            proposal,
        )
        self.assertIn("\n    environment: studio-release-automation\n", proposal)
        self.assertIn("private-key: ${{ secrets.RELEASE_PLZ_APP_PRIVATE_KEY }}", proposal)
        self.assertIn(
            "    uses: $/.github/workflows/release-pr.yml\n    secrets:\n"
            "      RELEASE_PLZ_APP_PRIVATE_KEY: ${{ secrets.RELEASE_PLZ_APP_PRIVATE_KEY }}",
            delivery,
        )


class ReleaseConfigTest(unittest.TestCase):
    def test_checked_in_release_config_passes_delivery(self):
        deliver.check_release_config("HEAD")

    def test_parser_bootstrap_requires_inherited_private_package(self):
        config = """[workspace]
git_only = true
release_always = false
git_tag_name = "v{{ version }}"
git_tag_enable = false
git_release_enable = false
[[package]]
name = "splot-cli"
git_tag_enable = true
[[package]]
name = "splot-parser"
git_only = false
"""
        root = """[workspace]
members = ["crates/splot-parser"]
[workspace.package]
version = "0.10.0"
publish = false
"""
        parser = """[package]
name = "splot-parser"
publish.workspace = true
version.workspace = true
"""
        files = {
            f"{SHA}:release-plz.toml": config,
            f"{SHA}:Cargo.toml": root,
            f"{SHA}:crates/splot-parser/Cargo.toml": parser,
        }
        with patch.object(deliver, "git", side_effect=lambda op, path: files[path]):
            deliver.check_release_config(SHA)
            for path, old, new in (
                ("release-plz.toml", "splot-parser", "another-package"),
                ("release-plz.toml", "git_only = false", "git_only = false\ngit_tag_enable = true"),
                ("release-plz.toml", "git_only = false", "git_only = false\ngit_release_enable = true"),
                ("Cargo.toml", "publish = false", "publish = true"),
                ("Cargo.toml", "0.10.0", "0.11.0"),
                ("crates/splot-parser/Cargo.toml", "publish.workspace = true", "publish = true"),
                ("crates/splot-parser/Cargo.toml", "publish.workspace = true", ""),
            ):
                key = f"{SHA}:{path}"
                with self.subTest(path=path, new=new), patch.dict(files, {key: files[key].replace(old, new)}):
                    with self.assertRaises(SystemExit):
                        deliver.check_release_config(SHA)


class RecoveryTest(unittest.TestCase):
    def setUp(self):
        repo = "fixture/splot"
        self.head = "c" * 40
        self.pr = {
            "number": 2, "user": {"login": "automation[bot]"},
            "head": {"repo": {"full_name": repo}, "ref": "release-plz-test", "sha": self.head},
            "base": {"repo": {"full_name": repo}, "ref": "main"},
            "merged_at": "2026-12-03T07:25:06Z", "merged_by": {"type": "User"}, "merge_commit_sha": SHA,
        }
        self.env = {
            "GITHUB_EVENT_NAME": "workflow_dispatch", "GITHUB_SHA": "d" * 40, "GITHUB_REPOSITORY": repo,
            "RELEASE_APP_SLUG": "automation", "RELEASE_PR": "2", "RELEASE_TAG": TAG,
            "CREATE_MISSING_TAG": "true", "RELEASE_PLZ": "/bin/release-plz", "RELEASE_SUPERSEDED_TAGS": "",
        }
        self.enterContext(patch.dict(os.environ, self.env))
        self.tags = {}
        self.releases = []
        self.enterContext(patch.object(deliver, "tags", return_value=self.tags))
        self.enterContext(patch.object(deliver, "releases", return_value=self.releases))
        self.enterContext(patch.object(deliver, "api", side_effect=lambda path: {
            "pulls/2": self.pr,
            f"contents/CHANGELOG.md?ref={self.head}": {"content": base64.b64encode(NOTES.encode())},
        }[path]))
        self.versions = {SHA: TAG[1:], f"{SHA}^": "0.1.0", "origin/main": TAG[1:]}
        self.enterContext(patch.object(deliver, "version_at", side_effect=self.versions.__getitem__))
        self.git = self.enterContext(patch.object(deliver, "git", side_effect=lambda *args: {
            ("show", "-s", "--format=%P", SHA): "e" * 40,
            ("show", f"{SHA}:CHANGELOG.md"): NOTES,
            ("-C", "tag-source", "rev-parse", "HEAD"): SHA,
        }[args]))
        self.enterContext(patch.object(deliver.subprocess, "run")).return_value.returncode = 0
        self.config = self.enterContext(patch.object(deliver, "check_release_config"))
        self.ci = self.enterContext(patch.object(deliver, "check_ci"))
        self.output = self.enterContext(patch.object(deliver, "output"))

    def test_missing_tag_checks_original_merge_and_runs_in_verified_checkout(self):
        deliver.find_candidate()
        self.config.assert_called_once_with(SHA)
        self.ci.assert_called_once_with(SHA, self.pr, wait=True)
        self.output.assert_any_call("sha", SHA)
        self.output.assert_any_call("create_tag", "true")
        os.environ["CREATE_TAG"] = "true"

        def release(command, *, cwd, text):
            self.assertEqual(cwd, "tag-source")
            self.assertEqual(command[:2], [self.env["RELEASE_PLZ"], "release"])
            return json.dumps({"releases": [{"package_name": "splot-cli", "version": TAG[1:], "tag": TAG}]})

        with (
            patch.object(deliver.subprocess, "check_output", side_effect=release) as tool,
            patch.object(deliver.time, "sleep", side_effect=lambda _: self.tags.update({TAG: SHA})) as delay,
        ):
            deliver.create_tag(TAG, SHA)
            delay.assert_called_once()
            with self.assertRaisesRegex(SystemExit, "already exists"):
                deliver.create_tag(TAG, SHA)
            tool.assert_called_once()

    def test_new_tag_must_appear_and_resolve_to_the_verified_merge(self):
        with patch.object(deliver.time, "sleep") as delay:
            with self.assertRaisesRegex(SystemExit, "did not list"):
                deliver.check_tag(TAG, SHA, just_created=True)
            self.assertGreater(delay.call_count, 0)
            delay.reset_mock()
            self.tags[TAG] = self.head
            with self.assertRaisesRegex(SystemExit, self.head):
                deliver.check_tag(TAG, SHA, just_created=True)
            self.tags[TAG] = SHA
            deliver.check_tag(TAG, SHA, just_created=True)
            delay.assert_not_called()

    def test_manual_recovery_requires_existing_tag_by_default(self):
        del os.environ["CREATE_MISSING_TAG"]
        with self.assertRaisesRegex(SystemExit, "must resolve"):
            deliver.find_candidate()
        self.tags[TAG] = SHA
        deliver.find_candidate()
        self.output.assert_any_call("create_tag", "false")
        os.environ["CREATE_TAG"] = "false"
        with patch.object(deliver.subprocess, "check_output") as tool:
            deliver.create_tag(TAG, SHA)
            tool.assert_not_called()

    def test_reject_conflicts_and_failed_ci_before_tag_creation(self):
        self.tags[TAG] = SHA
        with self.assertRaisesRegex(SystemExit, "already exists"):
            deliver.find_candidate()
        self.tags.clear()
        self.releases.append({"tag_name": TAG, "draft": True})
        with self.assertRaisesRegex(SystemExit, "already exists"):
            deliver.find_candidate()
        self.releases.clear()
        self.versions["origin/main"] = "0.2.0"
        with self.assertRaisesRegex(SystemExit, "current product version"):
            deliver.find_candidate()
        self.versions["origin/main"] = TAG[1:]
        self.ci.side_effect = SystemExit("CI failed")
        with self.assertRaisesRegex(SystemExit, "CI failed"):
            deliver.find_candidate()
        self.output.assert_not_called()
        os.environ["CREATE_TAG"] = "true"
        with self.assertRaisesRegex(SystemExit, "verified merge SHA"):
            deliver.create_tag(TAG, self.env["GITHUB_SHA"])


class ReleaseCiTest(unittest.TestCase):
    HEAD = "c" * 40
    BRANCH = "release-plz-bootstrap"
    REPO = "fixture/splot"

    def run_record(self, number, *, conclusion="success", status="completed", branch=None, sha=None):
        return {
            "run_number": number,
            "created_at": "2026-12-03T07:25:06Z",
            "status": status,
            "conclusion": conclusion,
            "head_branch": branch or self.BRANCH,
            "head_sha": sha or self.HEAD,
            "head_repository": {"full_name": self.REPO},
            "html_url": f"https://example.test/runs/{number}",
        }

    def check(self, pr_runs, *, wait=False):
        def api(endpoint, *, paginate=False):
            if "event=push" in endpoint:
                pages = [{"workflow_runs": [self.run_record(1, branch="main", sha=SHA)]}]
            else:
                pages = pr_runs(endpoint)
            return pages if paginate else pages[0]

        pr = {"head": {"sha": self.HEAD, "ref": self.BRANCH}}
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": self.REPO}), patch.object(deliver, "api", api):
            deliver.check_ci(SHA, pr, wait=wait)

    def test_newest_relevant_run_number_resolves_timestamp_ties(self):
        older = self.run_record(6797, conclusion="cancelled") | {"run_attempt": 2}
        newest = self.run_record(6798) | {"run_attempt": 1}
        other_branch = self.run_record(6799, conclusion="failure", branch="another-branch")
        other_repo = self.run_record(6800, conclusion="failure") | {
            "head_repository": {"full_name": "fork/splot"}
        }
        self.check(lambda _: [
            {"workflow_runs": [older, other_branch, other_repo]},
            {"workflow_runs": [newest]},
        ])

    def test_newest_pr_title_run_must_pass(self):
        for conclusion, status, message in (
            ("failure", "completed", "CI failed.*runs/2"),
            ("cancelled", "completed", "CI failed.*runs/2"),
            (None, "queued", "CI did not finish.*pr-title.yml"),
        ):
            with self.subTest(conclusion=conclusion, status=status):
                def pr_runs(endpoint):
                    runs = [self.run_record(1)]
                    if "pr-title.yml" in endpoint:
                        runs.append(self.run_record(2, conclusion=conclusion, status=status))
                    return [{"workflow_runs": runs}]

                with self.assertRaisesRegex(SystemExit, message):
                    self.check(pr_runs)

    def test_wait_rechecks_new_runs_after_an_earlier_success(self):
        def pr_runs(endpoint):
            if "pr-title.yml" in endpoint and not sleep.called:
                return [{"workflow_runs": [self.run_record(1, conclusion=None, status="queued")]}]
            if "ci.yml" in endpoint and sleep.called:
                return [{"workflow_runs": [self.run_record(2, conclusion="failure")]}]
            return [{"workflow_runs": [self.run_record(1)]}]

        with patch.object(deliver.time, "sleep") as sleep:
            with self.assertRaisesRegex(SystemExit, "CI failed.*runs/2"):
                self.check(pr_runs, wait=True)
        sleep.assert_called_once_with(30)


class BundleTest(unittest.TestCase):
    def write_bundle(self, directory, *, wrong_target=False):
        names = {
            "x86_64-unknown-linux-gnu": ("splot-x86_64-unknown-linux-gnu.tar.gz", "x86-64-v3"),
            "aarch64-apple-darwin": ("splot-aarch64-apple-darwin.tar.gz", "arm64"),
            "x86_64-pc-windows-msvc": ("splot-x86_64-pc-windows-msvc.zip", "x86-64-v3"),
        }
        expected = {}
        for target, (name, cpu) in names.items():
            path = directory / name
            member = f"splot-{TAG[1:]}-{target}/BUILD-METADATA.json"
            metadata = json.dumps({
                "version": TAG[1:], "source_sha": SHA, "cpu_baseline": cpu,
                "target": "x86_64-unknown-linux-gnu" if wrong_target and name.endswith(".zip") else target,
            }).encode()
            if name.endswith(".zip"):
                with zipfile.ZipFile(path, "w") as archive:
                    archive.writestr(member, metadata)
            else:
                with tarfile.open(path, "w:gz") as archive:
                    entry = tarfile.TarInfo(member)
                    entry.size = len(metadata)
                    archive.addfile(entry, io.BytesIO(metadata))
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            sidecar = directory / f"{name}.sha256"
            sidecar.write_bytes(f"{digest}  {name}\n".encode())
            expected[name] = ("sha256:" + digest, path.stat().st_size)
            expected[sidecar.name] = ("sha256:" + hashlib.sha256(sidecar.read_bytes()).hexdigest(),
                                      sidecar.stat().st_size)
        return expected

    def test_exact_filenames_and_metadata(self):
        with tempfile.TemporaryDirectory(dir=Path.cwd()) as temp:
            directory = Path(temp)
            expected = self.write_bundle(directory)
            self.assertEqual(deliver.asset_checksums(TAG, SHA, directory), expected)
            for name in (NAMES[0], NAMES[-1]):
                with self.subTest(name=name):
                    path = directory / name
                    data = path.read_bytes()
                    path.unlink()
                    with self.assertRaisesRegex(SystemExit, "exactly the three platform archives"):
                        deliver.asset_checksums(TAG, SHA, directory)
                    path.write_bytes(data)
            foreign = directory / "splot-other-platform.zip"
            foreign.touch()
            with self.assertRaisesRegex(SystemExit, "exactly the three platform archives"):
                deliver.asset_checksums(TAG, SHA, directory)
            foreign.unlink()
            (directory / NAMES[-1]).write_bytes(b"incorrect checksum\n")
            with self.assertRaisesRegex(SystemExit, "differs from the archive checksum"):
                deliver.asset_checksums(TAG, SHA, directory)

    def test_archive_has_different_platform(self):
        with tempfile.TemporaryDirectory(dir=Path.cwd()) as temp:
            directory = Path(temp)
            self.write_bundle(directory, wrong_target=True)
            with self.assertRaisesRegex(SystemExit, r"windows-msvc\.zip differs from the release candidate"):
                deliver.asset_checksums(TAG, SHA, directory)


class PublicationTest(unittest.TestCase):
    def setUp(self):
        self.release = {
            "id": 1,
            "tag_name": TAG,
            "target_commitish": "main",
            "body": (
                f"{NOTES}\n\n<!-- splot-release source={SHA} pr=2 -->"
                f"\n<!-- splot-assets {json.dumps(EXPECTED)} -->"
            ),
            "name": TAG,
            "author": {"login": "github-actions[bot]"},
            "draft": True,
            "prerelease": False,
        }
        self.assets = {}
        self.expected = EXPECTED
        self.writes = []
        self.fail_upload = None
        self.releases = [self.release]
        self.latest = self.release
        self.environment = {"GITHUB_REPOSITORY": "fixture/splot", "RELEASE_SUPERSEDED_TAGS": ""}
        patches = (
            patch.dict(os.environ, self.environment),
            patch.object(deliver, "api", side_effect=self.api),
            patch.object(deliver, "git", return_value=NOTES),
            patch.object(deliver, "check_ci"),
            patch.object(deliver, "output"),
            patch.object(deliver.subprocess, "run", side_effect=self.upload),
        )
        for patcher in patches:
            self.addCleanup(patcher.stop)
            patcher.start()

    def api(self, endpoint, *args, paginate=False):
        if endpoint == "tags?per_page=100":
            return [[{"name": TAG, "commit": {"sha": SHA}}]]
        if endpoint == "releases?per_page=100":
            return [self.releases]
        if endpoint == "releases/latest":
            self.assertFalse(self.latest["draft"])
            return self.latest
        if endpoint == "pulls/2":
            return {"number": 2}
        if endpoint == "releases":
            self.assertEqual(args[:2], ("--method", "POST"))
            self.assertIn(f"tag_name={TAG}", args)
            self.assertFalse(any(arg.startswith("target_commitish=") for arg in args))
            self.assertIn("draft=true", args)
            self.assertIn("make_latest=false", args)
            self.assertFalse(self.releases)
            self.assertIn(f"body={deliver.asset_record(deliver.notes_and_identity(TAG, SHA, '2'), self.expected)}", args)
            self.releases.append(self.release)
            self.writes.append("create draft")
            return self.release
        if endpoint == "releases/1":
            if args[:3] == ("--method", "PATCH", "-f"):
                self.assertTrue(self.release["draft"])
                self.assertTrue(all(asset["state"] == "starter" for asset in self.assets.values()))
                self.release["body"] = args[3].removeprefix("body=")
                self.expected = deliver.recorded_assets(
                    TAG, deliver.notes_and_identity(TAG, SHA, "2"), self.release
                )
                self.writes.append("record rebuilt bundle")
            elif args:
                self.assertEqual(args, ("--method", "PATCH", "-F", "draft=false",
                                        "-F", "prerelease=false", "-f", "make_latest=true"))
                self.assertEqual(self.assets.keys(), self.expected.keys())
                self.assertTrue(all(asset["state"] == "uploaded" for asset in self.assets.values()))
                self.writes.append("publish")
                self.release["draft"] = False
            return self.release
        if endpoint == "releases/1/assets?per_page=100":
            return [list(self.assets.values())]
        self.assertEqual(endpoint, "releases/assets/2")
        self.assertEqual(args, ("--method", "DELETE"))
        self.assertTrue(self.release["draft"])
        name = next(name for name, asset in self.assets.items() if asset.get("id") == 2)
        self.assertEqual(self.assets[name]["state"], "starter")
        del self.assets[name]
        self.writes.append("remove starter")

    def upload(self, command, *, check):
        path = Path(command[-1])
        name = path.name
        self.assertTrue(self.release["draft"])
        self.assertNotIn(name, self.assets)
        self.writes.append(name)
        if name == self.fail_upload:
            self.assets[name] = {"id": 2, "name": name, "state": "starter", "size": 0}
            raise subprocess.CalledProcessError(1, command)
        digest, size = self.expected[name]
        if name.endswith(".sha256"):
            self.assertEqual(("sha256:" + deliver.digest(path), path.stat().st_size), (digest, size))
        self.assets[name] = {"name": name, "state": "uploaded", "digest": digest, "size": size}

    def test_tag_change_during_draft_creation_stops_before_upload(self):
        self.releases.clear()
        with (
            patch.object(deliver, "asset_checksums", return_value=EXPECTED),
            patch.object(deliver, "tags", side_effect=lambda: {TAG: "b" * 40 if self.releases else SHA}),
            self.assertRaisesRegex(SystemExit, "resolves to"),
        ):
            deliver.publish(TAG, SHA, "2", Path.cwd())
        self.assertEqual(self.writes, ["create draft"])

    def test_interrupted_upload_reuses_matching_assets_and_public_release(self):
        self.releases.clear()
        failed = NAMES[2]
        self.fail_upload = failed
        with (
            tempfile.TemporaryDirectory(dir=Path.cwd()) as temp,
            patch.object(deliver, "asset_checksums", return_value=EXPECTED) as bundle,
        ):
            directory = Path(temp)
            for name, data in SIDECARS.items():
                (directory / name).write_bytes(data)
            with self.assertRaises(subprocess.CalledProcessError):
                deliver.publish(TAG, SHA, "2", directory)
            self.assertTrue(self.release["draft"])
            self.assertEqual(self.writes, ["create draft", *NAMES[:3]])
            bundle.assert_called_once_with(TAG, SHA, directory)
            deliver.find_draft_archive(TAG, SHA, "2")
            deliver.output.assert_not_called()

            self.fail_upload = None
            bundle.reset_mock()
            deliver.publish(TAG, SHA, "2", directory)
            bundle.assert_called_once_with(TAG, SHA, directory)
            self.assertFalse(self.release["draft"])
            self.assertEqual(self.writes, ["create draft", *NAMES[:3], "remove starter", *NAMES[2:], "publish"])
            writes = self.writes.copy()

            bundle.reset_mock()
            deliver.check_ci.reset_mock()
            deliver.publish(TAG, SHA, "2", directory)
            bundle.assert_not_called()
            deliver.check_ci.assert_not_called()
            self.assertEqual(self.writes, writes)

    def test_missing_checksum_needs_no_retained_archive(self):
        self.fail_upload = NAMES[-1]
        with (
            tempfile.TemporaryDirectory(dir=Path.cwd()) as temp,
            patch.object(deliver, "asset_checksums", return_value=EXPECTED) as bundle,
        ):
            directory = Path(temp)
            for name, data in SIDECARS.items():
                (directory / name).write_bytes(data)
            with self.assertRaises(subprocess.CalledProcessError):
                deliver.publish(TAG, SHA, "2", directory)
            self.assertTrue(self.release["draft"])
            deliver.find_draft_archive(TAG, SHA, "2")
            deliver.output.assert_called_once_with("available", "true")

            self.fail_upload = None
            bundle.reset_mock()
            deliver.publish(TAG, SHA, "2", directory / "recovered")
            bundle.assert_not_called()
            self.assertEqual(self.writes, [*NAMES, "remove starter", NAMES[-1], "publish"])
            self.assertFalse(self.release["draft"])

    def test_public_verification_rejects_bad_assets_and_latest(self):
        self.release["draft"] = False
        self.assets = {
            name: {"name": name, "state": "uploaded", "digest": digest, "size": size}
            for name, (digest, size) in EXPECTED.items()
        }
        self.assertTrue(deliver.verify_public_release(TAG, SHA, "2"))
        name = NAMES[-2]
        asset = self.assets.pop(name)
        with self.assertRaisesRegex(SystemExit, "is incomplete"):
            deliver.verify_public_release(TAG, SHA, "2")
        self.assets["foreign.zip"] = asset | {"name": "foreign.zip"}
        with self.assertRaisesRegex(SystemExit, "Unexpected release asset foreign.zip"):
            deliver.verify_public_release(TAG, SHA, "2")
        del self.assets["foreign.zip"]
        self.assets[name] = asset | {"digest": "sha256:" + "d" * 64}
        with self.assertRaisesRegex(SystemExit, "different checksum or size"):
            deliver.verify_public_release(TAG, SHA, "2")
        self.assets[name] = asset
        self.latest = self.release | {"id": 2, "tag_name": "v0.1.0"}
        with self.assertRaisesRegex(SystemExit, "as the latest release"):
            deliver.verify_public_release(TAG, SHA, "2")
        self.assertEqual(self.writes, [])

    def test_manual_recovery_can_record_a_rebuilt_bundle_before_upload(self):
        archive, checksum = NAMES[:2]
        new_digest = "e" * 64
        sidecar = f"{new_digest}  {archive}\n".encode()
        rebuilt = EXPECTED | {
            archive: ("sha256:" + new_digest, 12),
            checksum: ("sha256:" + hashlib.sha256(sidecar).hexdigest(), len(sidecar)),
        }
        with (
            tempfile.TemporaryDirectory(dir=Path.cwd()) as temp,
            patch.object(deliver, "asset_checksums", return_value=rebuilt),
        ):
            directory = Path(temp)
            for name, data in (SIDECARS | {checksum: sidecar}).items():
                (directory / name).write_bytes(data)
            with patch.dict(os.environ, {"GITHUB_EVENT_NAME": "push"}):
                with self.assertRaisesRegex(SystemExit, "differs from the records"):
                    deliver.publish(TAG, SHA, "2", directory)
            self.assertEqual(self.writes, [])

            with patch.dict(os.environ, {"GITHUB_EVENT_NAME": "workflow_dispatch"}):
                digest, size = EXPECTED[checksum]
                self.assets[checksum] = {
                    "name": checksum, "state": "uploaded", "digest": digest, "size": size,
                }
                with self.assertRaisesRegex(SystemExit, "differs from the records"):
                    deliver.publish(TAG, SHA, "2", directory)
                self.assertEqual(self.writes, [])
                self.assets.clear()
                self.assets[archive] = {"id": 2, "name": archive, "state": "starter", "size": 0}
                deliver.publish(TAG, SHA, "2", directory)

            self.assertEqual(self.expected, rebuilt)
            self.assertEqual(self.writes, ["record rebuilt bundle", "remove starter", *NAMES, "publish"])
            self.assertFalse(self.release["draft"])

    def test_incomplete_public_predecessor_blocks_upkeep_and_delivery(self):
        self.release["draft"] = False
        self.release["assets"] = []
        with (
            patch.object(deliver, "tags", return_value={TAG: SHA}),
            patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": ""}),
        ):
            next_tag = "v0.1.2"
            with self.assertRaisesRegex(SystemExit, "is incomplete"):
                deliver.check_order(TAG, [self.release], preparing=True)
            with self.assertRaisesRegex(SystemExit, "is incomplete"):
                deliver.check_order(next_tag, [self.release])
            self.release["assets"] = [
                {"name": name, "state": "uploaded", "digest": digest, "size": size}
                for name, (digest, size) in EXPECTED.items()
            ]
            self.assertTrue(deliver.check_order(TAG, [self.release], preparing=True))
            self.assertTrue(deliver.check_order(next_tag, [self.release]))
            with self.assertRaisesRegex(SystemExit, "A newer stable release already exists"):
                deliver.check_order("v0.1.0", [self.release])

    def test_legacy_public_predecessor_and_same_tag_verification(self):
        tag = "v0.1.0"
        notes = NOTES.replace(TAG[1:], tag[1:])
        archive = "splot-0.1.0-x86_64-unknown-linux-gnu.tar.gz"
        assets = {
            name: ("sha256:" + "b" * 64, 10) for name in (archive, f"{archive}.sha256")
        }
        self.release.update({
            "tag_name": tag, "name": tag, "draft": False,
            "body": deliver.asset_record(f"{notes}\n\n<!-- splot-release source={SHA} pr=2 -->", assets),
        })
        self.assets = {
            name: {"name": name, "state": "uploaded", "digest": digest, "size": size}
            for name, (digest, size) in assets.items()
        }
        self.release["assets"] = list(self.assets.values())
        with patch.object(deliver, "tags", return_value={tag: SHA}), patch.object(deliver, "git", return_value=notes):
            self.assertTrue(deliver.check_order(TAG, self.releases))
            self.assertTrue(deliver.verify_public_release(tag, SHA, "2"))
            self.releases.append(self.release | {"id": 2, "tag_name": TAG})
            self.latest = self.releases[-1]
            self.assertTrue(deliver.verify_public_release(tag, SHA, "2"))
        self.assertEqual(self.writes, [])

    def test_supersession_requires_exact_unpublished_tag(self):
        with patch.object(deliver, "tags", return_value={TAG: SHA}):
            with patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": ""}):
                self.assertFalse(deliver.check_order(TAG, [], preparing=True))
                with self.assertRaisesRegex(SystemExit, "Complete the delivery"):
                    deliver.check_order("v0.1.2", [])
            with patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": f"{TAG}={'d' * 40}"}):
                with self.assertRaisesRegex(SystemExit, "full Git SHA"):
                    deliver.check_order("v0.1.2", [])
            with patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": f"{TAG}={SHA}"}):
                deliver.check_order("v0.1.2", [])
                self.assertTrue(deliver.check_order(TAG, [], preparing=True))
                with self.assertRaisesRegex(SystemExit, "is superseded"):
                    deliver.check_order(TAG, [])
                self.release["draft"] = False
                with self.assertRaisesRegex(SystemExit, "unpublished tag"):
                    deliver.check_order("v0.1.2", [self.release])
