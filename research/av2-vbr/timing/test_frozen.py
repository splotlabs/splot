# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Metadata fixtures only. No holdout or native benchmark result is generated."""

import hashlib
import os
import struct
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import frozen
import native
import setup_plan
from native import campaign, digest, load


class RegisterTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        repo = os.environ.get("SPLOT_BASE")
        if not repo:
            substitute = patch.object(frozen.manifest, "exclusions", return_value=(set(), set()))
            substitute.start()
            self.addCleanup(substitute.stop)
            repo = self.root
        register = frozen.manifest.template()
        for index, row in enumerate(register["titles"]):
            row.update(
                title_id=f"Metadata-{index}",
                original_id=f"Stub-{index}",
                provenance=f"studio/metadata-{index}",
                rights="Test-only metadata",
                raw_master=True,
                full_range=False,
                source=f"private/frame{index}.y4m",
                chroma="420jpeg" if row["depth"] == 8 else "420p10",
                input_sha256=hashlib.sha256(str(index).encode()).hexdigest(),
            )
        path = self.root / "sealed.json"
        campaign.write_json(path, register)
        stage = self.root / "staging.json"
        self.report = frozen.manifest.validate(path, Path(repo))
        # A local fixture for checking receipt integration. No master files are used.
        campaign.write_json(stage, dict(self.report, verified_y4m=41))
        builds = {}
        executables = {}
        for name, revision in (
            ("stock", frozen.BASE),
            ("test", "2" * 40),
            ("oracle", frozen.ORACLE),
        ):
            exe = self.root / name
            exe.write_bytes(struct.pack("<5I", 0xFEEDFACF, 0x0100000C, 0, 2, 0) + name.encode())
            exe.chmod(0o700)
            executables[name] = str(exe)
            builds[str(exe)] = {
                "revision": revision,
                "checkout": str(repo),
                "binary_sha256": digest(exe),
                "build_command": "example",
                "target_flags": "example",
                "toolchain": "example",
            }
        stock = executables["stock"]
        settings = {}
        for name, label, count in (
            ("one", "stock", 1),
            ("two", "stock", 2),
            ("candidate", "test", 2),
        ):
            settings[name] = {
                "engine": "splot",
                "binary": executables[label],
                "preset": 8,
                "passes": count,
                "keyint": 120,
            }
        self.profile = {
            "mode": "frozen",
            "base_sha": frozen.BASE,
            "candidate_sha": "2" * 40,
            "sealed_file": str(path),
            "sealed_sha256": digest(path),
            "staging_file": str(stage),
            "media_root": str(self.root / "never-opened"),
            "builds": builds,
            "tools": {"splot": stock, "frame_score": stock, "avmdec": executables["oracle"]},
            "tool_hashes": {
                "scorer_sha256": digest(stock),
                "frame_score_sha256": digest(stock),
                "avmdec_sha256": digest(executables["oracle"]),
            },
            "settings": settings,
            "comparisons": [["two", "candidate"], ["one", "candidate"]],
        }
        self.info = {
            "os": "Darwin",
            "arch": "arm64",
            "model": "Apple M2 Max",
            "translated": "0",
            "performance": "8",
            "efficiency": "4",
            "logical": 12,
        }
        self.plan = frozen.expand(self.profile)
        self.profile["suite_sha256"] = native.suite_digest(self.plan, self.plan["points"])

    def configure(self, profile):
        with (
            patch.object(native, "verify_build"),
            patch.object(native.host, "inventory", return_value=self.info),
        ):
            setup_plan.configure(profile, "apple", "1T", self.root / "plan")

    def test_metadata_only_expansion_and_locked_plan(self):
        self.configure(self.profile)
        stored = load(self.root / "plan/plan.json")
        jobs = load(self.root / "plan/campaign.json")["points"]
        self.assertEqual(len(jobs), 41 * 4 * 3)
        self.assertEqual(len(stored["pairs"]), 41 * 4 * 2)
        self.assertEqual(stored["suite_sha256"], self.profile["suite_sha256"])
        frozen.audit_grid(stored, jobs)
        self.assertFalse(Path(stored["media_root"]).exists())
        self.assertEqual({j["suite"] for j in jobs.values()}, {"short", "long", "main"})
        self.assertTrue(all(j["split"] == "sealed" for j in jobs.values()))

    def test_reject_incomplete_staging_and_failed_freeze(self):
        profile = self.profile
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.configure(dict(profile, sealed_sha256="b" * 64))
        with self.assertRaisesRegex(ValueError, "suite differs"):
            self.configure(dict(profile, suite_sha256="c" * 64))
        with self.assertRaisesRegex(ValueError, "incorrect stock"):
            self.configure(dict(profile, base_sha="3" * 40))
        with self.assertRaisesRegex(ValueError, "no approved"):
            self.configure({"mode": "no-go"})
        campaign.write_json(Path(profile["staging_file"]), self.report)
        with self.assertRaisesRegex(ValueError, "staging"):
            self.configure(profile)

    def test_require_exact_decoder_and_harness(self):
        builds = dict(self.profile["builds"])
        oracle = self.profile["tools"]["avmdec"]
        builds[oracle] = dict(builds[oracle], revision="3" * 40)
        with self.assertRaisesRegex(ValueError, "pinned AVM"):
            self.configure(dict(self.profile, builds=builds))
        with (
            patch.object(frozen, "sources", return_value={"campaign.py": "changed"}),
            self.assertRaisesRegex(ValueError, "suite differs"),
        ):
            self.configure(self.profile)

    def test_native_architecture(self):
        file = self.root / "host-fixture"
        elf = b"\x7fELF\x02\x01" + bytes(10) + struct.pack("<HH", 3, 62)
        arm = struct.pack("<5I", 0xFEEDFACF, 0x0100000C, 0, 2, 0)
        universal = struct.pack(">III", 0xCAFEBABE, 1, 0x0100000C) + bytes(16)
        for header, system in ((elf, "Linux"), (arm, "Darwin"), (universal, "Darwin")):
            file.write_bytes(header)
            native.host.require_native(file, system)
            with self.assertRaisesRegex(ValueError, "native executable"):
                native.host.require_native(file, "Linux" if system == "Darwin" else "Darwin")
        for invalid in (
            arm[:10],
            b"#!/bin/false",
            struct.pack("<5I", 0xFEEDFACF, 0x01000007, 0, 2, 0),
        ):
            file.write_bytes(invalid)
            with self.assertRaisesRegex(ValueError, "native executable"):
                native.host.require_native(file, "Darwin")

    def test_reject_swapped_titles_rates_roles_or_duplicate_controls(self):
        titles = frozen.title_register(self.profile, True)
        jobs = self.plan["points"]
        first = next(iter(jobs))
        for field, value in (
            ("class", "wrong"),
            ("fps", "24"),
            ("input_sha256", "other"),
            ("source", "wrong"),
            ("target_kbps", 1),
            ("title_id", "missing"),
            ("keyint", 99),
            ("frames", 1),
            ("split", "dev"),
        ):
            changed = dict(jobs)
            changed[first] = dict(jobs[first], **{field: value})
            with self.subTest(field=field), self.assertRaises(ValueError):
                frozen.check_grid(self.plan, changed, titles)
        with self.assertRaisesRegex(ValueError, "duplicate"):
            frozen.check_grid(self.plan, dict(jobs, duplicate=jobs[first]), titles)
        with self.assertRaisesRegex(ValueError, "missing stock"):
            frozen.expand(dict(self.profile, comparisons=[["two", "candidate"]]))
        with self.assertRaisesRegex(ValueError, "reversed"):
            frozen.expand(
                dict(self.profile, comparisons=[["candidate", "two"], ["one", "candidate"]])
            )

    def test_approved_extra_grid_and_archive_replay(self):
        plan = frozen.expand(dict(self.profile, midpoints_for=["Metadata-0"]))
        self.assertEqual(len(plan["points"]), (41 * 4 + 3) * 3)
        self.assertNotEqual(native.suite_digest(plan, plan["points"]), self.profile["suite_sha256"])
        frozen.audit_grid(plan, plan["points"])
        partial = {k: v for k, v in plan["points"].items() if v["suite"] != "long"}
        with self.assertRaisesRegex(ValueError, "incomplete"):
            frozen.audit_grid(plan, partial)
        with self.assertRaisesRegex(ValueError, "unknown title"):
            frozen.expand(dict(self.profile, midpoints_for=["not-approved"]))

    def test_registered_ladder_keeps_all_three_midpoints_or_none(self):
        title = next(iter(frozen.title_register(self.profile, False).values()))
        targets = [48, 96, 192, 384]
        titles = {title["title_id"]: dict(title, targets_kbps=targets)}
        with patch.object(frozen, "title_register", return_value=titles):
            frozen.expand(self.profile)
            full = frozen.expand(dict(self.profile, midpoints_for=list(titles)))
        for omitted in ({136, 272}, {68}, {96, 136, 272}):
            jobs = {k: v for k, v in full["points"].items() if v["target_kbps"] not in omitted}
            pairs = [[a, b] for a, b in full["pairs"] if a in jobs and b in jobs]
            with self.subTest(omitted=omitted), self.assertRaisesRegex(ValueError, "incomplete"):
                frozen.check_grid(dict(full, pairs=pairs), jobs, titles)

    def test_reject_partial_settings_and_directed_comparisons_in_archive(self):
        profile = dict(
            self.profile,
            midpoints_for=["Metadata-0"],
            comparisons=[*self.profile["comparisons"], ["one", "two"]],
        )
        full = frozen.expand(profile)
        jobs = full["points"]
        frozen.audit_grid(full, jobs)
        titles = frozen.title_register(self.profile, False)
        base = titles["Metadata-0"]["targets_kbps"]
        for dropped in ("setting", "comparison"):
            points = {
                k: v
                for k, v in jobs.items()
                if not (
                    dropped == "setting"
                    and v["setting"] == "one"
                    and v["title_id"] == "Metadata-0"
                    and v["target_kbps"] not in base
                )
            }
            pairs = [
                [a, b]
                for a, b in full["pairs"]
                if a in points
                and b in points
                and not (
                    dropped == "comparison"
                    and jobs[a]["title_id"] == "Metadata-0"
                    and jobs[b]["setting"] == "two"
                    and jobs[a]["target_kbps"] not in base
                )
            ]
            plan = dict(full, pairs=pairs)
            with self.subTest(dropped=dropped), self.assertRaisesRegex(ValueError, "incomplete"):
                frozen.check_grid(plan, points, titles)
            with self.subTest(dropped=dropped), self.assertRaisesRegex(ValueError, "incomplete"):
                frozen.audit_grid(plan, points)
