# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import deliver


TAG = "v0.1.0"
SHA = "a" * 40
NAME, CHECKSUM = deliver.bundle_names(TAG)
EXPECTED = {NAME: ("sha256:" + "b" * 64, 10), CHECKSUM: ("sha256:" + "c" * 64, 20)}
NOTES = "## [0.1.0](https://example.test/releases/v0.1.0) - 2026-12-03\n\n- Release notes."


class PublicationTest(unittest.TestCase):
    def setUp(self):
        self.release = {
            "id": 1,
            "tag_name": TAG,
            "target_commitish": "main",
            "body": f"{NOTES}\n\n<!-- splot-release source={SHA} pr=2 -->",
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
        digest, size = EXPECTED[name]
        self.assets[name] = {"name": name, "state": "uploaded", "digest": digest, "size": size}

    def test_interrupted_upload_reuses_matching_asset_and_public_release(self):
        with (
            patch.dict(os.environ, {"GITHUB_REPOSITORY": "fixture/splot", "RELEASE_SUPERSEDED_TAGS": ""}),
            patch.object(deliver, "api", side_effect=self.api),
            patch.object(deliver, "asset_checksums", return_value=EXPECTED),
            patch.object(deliver, "git", return_value=NOTES),
            patch.object(deliver, "check_ci"),
            patch.object(deliver.subprocess, "run", side_effect=self.upload),
        ):
            with self.assertRaises(subprocess.CalledProcessError):
                deliver.publish(TAG, SHA, "2", Path("bundle"))
            self.assertTrue(self.release["draft"])
            self.assertEqual(self.writes, [NAME, CHECKSUM])

            self.fail_upload = False
            deliver.publish(TAG, SHA, "2", Path("bundle"))
            self.assertFalse(self.release["draft"])
            self.assertEqual(self.writes, [NAME, CHECKSUM, "remove starter", CHECKSUM, "publish"])
            writes = self.writes.copy()

            deliver.publish(TAG, SHA, "2", Path("bundle"))
            self.assets[NAME]["digest"] = "sha256:" + "d" * 64
            with self.assertRaisesRegex(SystemExit, "different checksum or size"):
                deliver.publish(TAG, SHA, "2", Path("bundle"))
            self.assertEqual(self.writes, writes)

    def test_supersession_requires_exact_unpublished_tag(self):
        with patch.object(deliver, "tags", return_value={TAG: SHA}):
            with patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": ""}):
                with self.assertRaisesRegex(SystemExit, "Complete the delivery"):
                    deliver.check_order("v0.1.1", [])
            with patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": f"{TAG}={'d' * 40}"}):
                with self.assertRaisesRegex(SystemExit, "full Git SHA"):
                    deliver.check_order("v0.1.1", [])
            with patch.dict(os.environ, {"RELEASE_SUPERSEDED_TAGS": f"{TAG}={SHA}"}):
                deliver.check_order("v0.1.1", [])
                with self.assertRaisesRegex(SystemExit, "is superseded"):
                    deliver.check_order(TAG, [])
                self.release["draft"] = False
                with self.assertRaisesRegex(SystemExit, "unpublished tag"):
                    deliver.check_order("v0.1.1", [self.release])
