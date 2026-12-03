# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import deliver


TAG = "v0.1.0"
SHA = "a" * 40
NAME, CHECKSUM = deliver.bundle_names(TAG)
ARCHIVE_DIGEST = "b" * 64
SIDECAR = f"{ARCHIVE_DIGEST}  {NAME}\n".encode()
EXPECTED = {
    NAME: ("sha256:" + ARCHIVE_DIGEST, 10),
    CHECKSUM: ("sha256:" + hashlib.sha256(SIDECAR).hexdigest(), len(SIDECAR)),
}
NOTES = "## [0.1.0](https://example.test/releases/v0.1.0) - 2026-12-03\n\n- Release notes."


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
        self.fail_upload = True

    def api(self, endpoint, *args, paginate=False):
        if endpoint == "tags?per_page=100":
            return [[{"name": TAG, "commit": {"sha": SHA}}]]
        if endpoint == "releases?per_page=100":
            return [[self.release]]
        if endpoint == "pulls/2":
            return {"number": 2}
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
        name = Path(command[-1]).name
        self.assertTrue(self.release["draft"])
        self.assertNotIn(name, self.assets)
        self.writes.append(name)
        if name == CHECKSUM and self.fail_upload:
            self.assets[name] = {"id": 2, "name": name, "state": "starter", "size": 0}
            raise subprocess.CalledProcessError(1, command)
        digest, size = self.expected[name]
        if name == CHECKSUM:
            self.assertEqual("sha256:" + deliver.digest(Path(command[-1])), digest)
        self.assets[name] = {"name": name, "state": "uploaded", "digest": digest, "size": size}

    def test_interrupted_upload_reuses_matching_asset_and_public_release(self):
        with (
            tempfile.TemporaryDirectory(dir=Path.cwd()) as temp,
            patch.dict(os.environ, {"GITHUB_REPOSITORY": "fixture/splot", "RELEASE_SUPERSEDED_TAGS": ""}),
            patch.object(deliver, "api", side_effect=self.api),
            patch.object(deliver, "asset_checksums", return_value=EXPECTED) as bundle,
            patch.object(deliver, "git", return_value=NOTES),
            patch.object(deliver, "check_ci"),
            patch.object(deliver, "output") as output,
            patch.object(deliver.subprocess, "run", side_effect=self.upload),
        ):
            original = Path(temp) / "original"
            with self.assertRaises(subprocess.CalledProcessError):
                deliver.publish(TAG, SHA, "2", original)
            self.assertTrue(self.release["draft"])
            self.assertEqual(self.writes, [NAME, CHECKSUM])
            bundle.assert_called_once_with(TAG, SHA, original)

            self.fail_upload = False
            bundle.reset_mock()
            deliver.find_draft_archive(TAG, SHA, "2")
            output.assert_called_once_with("available", "true")
            recovered = Path(temp) / "recovered"
            deliver.publish(TAG, SHA, "2", recovered)
            self.assertFalse(self.release["draft"])
            self.assertEqual(self.writes, [NAME, CHECKSUM, "remove starter", CHECKSUM, "publish"])
            writes = self.writes.copy()

            with patch.object(deliver, "check_ci") as ci:
                self.assertTrue(deliver.verify_public_release(TAG, SHA, "2"))
                self.assets[NAME]["digest"] = "sha256:" + "d" * 64
                with self.assertRaisesRegex(SystemExit, "different checksum or size"):
                    deliver.verify_public_release(TAG, SHA, "2")
                ci.assert_not_called()
            self.assertEqual(self.writes, writes)
            bundle.assert_not_called()

    def test_manual_recovery_can_record_a_rebuilt_bundle_before_upload(self):
        new_digest = "e" * 64
        sidecar = f"{new_digest}  {NAME}\n".encode()
        rebuilt = {
            NAME: ("sha256:" + new_digest, 12),
            CHECKSUM: ("sha256:" + hashlib.sha256(sidecar).hexdigest(), len(sidecar)),
        }
        self.fail_upload = False
        with (
            tempfile.TemporaryDirectory(dir=Path.cwd()) as temp,
            patch.dict(os.environ, {"GITHUB_REPOSITORY": "fixture/splot", "RELEASE_SUPERSEDED_TAGS": ""}),
            patch.object(deliver, "api", side_effect=self.api),
            patch.object(deliver, "asset_checksums", return_value=rebuilt),
            patch.object(deliver, "git", return_value=NOTES),
            patch.object(deliver, "check_ci"),
            patch.object(deliver.subprocess, "run", side_effect=self.upload),
        ):
            directory = Path(temp)
            (directory / CHECKSUM).write_bytes(sidecar)
            with patch.dict(os.environ, {"GITHUB_EVENT_NAME": "push"}):
                with self.assertRaisesRegex(SystemExit, "differs from the records"):
                    deliver.publish(TAG, SHA, "2", directory)
            self.assertEqual(self.writes, [])

            with patch.dict(os.environ, {"GITHUB_EVENT_NAME": "workflow_dispatch"}):
                digest, size = EXPECTED[CHECKSUM]
                self.assets[CHECKSUM] = {
                    "name": CHECKSUM, "state": "uploaded", "digest": digest, "size": size,
                }
                with self.assertRaisesRegex(SystemExit, "differs from the records"):
                    deliver.publish(TAG, SHA, "2", directory)
                self.assertEqual(self.writes, [])
                self.assets.clear()
                self.assets[NAME] = {"id": 2, "name": NAME, "state": "starter", "size": 0}
                deliver.publish(TAG, SHA, "2", directory)

            self.assertEqual(self.expected, rebuilt)
            self.assertEqual(
                self.writes, ["record rebuilt bundle", "remove starter", NAME, CHECKSUM, "publish"]
            )
            self.assertFalse(self.release["draft"])

    def test_incomplete_public_predecessor_blocks_upkeep_and_delivery(self):
        self.release["draft"] = False
        self.release["assets"] = []
        with (
            patch.object(deliver, "tags", return_value={TAG: SHA}),
            patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": ""}),
        ):
            with self.assertRaisesRegex(SystemExit, "is incomplete"):
                deliver.check_order(TAG, [self.release], preparing=True)
            with self.assertRaisesRegex(SystemExit, "is incomplete"):
                deliver.check_order("v0.1.1", [self.release])
            self.release["assets"] = [
                {"name": name, "state": "uploaded", "digest": digest, "size": size}
                for name, (digest, size) in EXPECTED.items()
            ]
            self.assertTrue(deliver.check_order(TAG, [self.release], preparing=True))
            self.assertTrue(deliver.check_order("v0.1.1", [self.release]))

    def test_supersession_requires_exact_unpublished_tag(self):
        with patch.object(deliver, "tags", return_value={TAG: SHA}):
            with patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": ""}):
                self.assertFalse(deliver.check_order(TAG, [], preparing=True))
                with self.assertRaisesRegex(SystemExit, "Complete the delivery"):
                    deliver.check_order("v0.1.1", [])
            with patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": f"{TAG}={'d' * 40}"}):
                with self.assertRaisesRegex(SystemExit, "full Git SHA"):
                    deliver.check_order("v0.1.1", [])
            with patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": f"{TAG}={SHA}"}):
                deliver.check_order("v0.1.1", [])
                self.assertTrue(deliver.check_order(TAG, [], preparing=True))
                with self.assertRaisesRegex(SystemExit, "is superseded"):
                    deliver.check_order(TAG, [])
                self.release["draft"] = False
                with self.assertRaisesRegex(SystemExit, "unpublished tag"):
                    deliver.check_order("v0.1.1", [self.release])
