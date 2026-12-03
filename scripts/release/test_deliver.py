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
            if args:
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
        self.assertEqual(self.assets[CHECKSUM]["state"], "starter")
        del self.assets[CHECKSUM]
        self.writes.append("remove starter")

    def upload(self, command, *, check):
        name = Path(command[-1]).name
        self.assertTrue(self.release["draft"])
        self.assertNotIn(name, self.assets)
        self.writes.append(name)
        if name == CHECKSUM and self.fail_upload:
            self.assets[name] = {"id": 2, "name": name, "state": "starter", "size": 0}
            raise subprocess.CalledProcessError(1, command)
        if name == CHECKSUM:
            self.assertEqual(Path(command[-1]).read_bytes(), SIDECAR)
        digest, size = EXPECTED[name]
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
