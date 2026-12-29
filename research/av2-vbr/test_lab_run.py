# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import lab_probe
import lab_run as run
from lab_settings import job, policy


class ExperimentalTiming(unittest.TestCase):
    def test_isolation(self):
        for name in ("stock", "align", "fast", "one", "prior", "prior_full", "noise", "damped"):
            point = job(Path.cwd(), "moving", name, 8, 96, 120, 0)
            with patch.dict(os.environ, {}, clear=True):
                with self.assertRaises(RuntimeError), policy(point):
                    self.assertEqual(os.environ, point["experiment"])
                    raise RuntimeError
                self.assertEqual(len(os.environ), 0)
                bad = dict(point, experiment={"SPLOT_OBSERVE": "x"})
                with self.assertRaises(ValueError), policy(bad):
                    self.fail("unexpected parameter accepted")
                os.environ["SPLOT_RND_TPL"] = "noise"
                with self.assertRaises(ValueError), policy(point):
                    self.fail("inherited environment")
        for title, arm in (("unregistered", "stock"), ("moving", "unregistered")):
            with self.assertRaises(ValueError):
                job(".", title, arm, 8, 96, 120, 0)

    def test_clean_entry(self):
        for module in (run, lab_probe):
            subprocess.run(
                [sys.executable, module.__file__, "--help"], stdout=subprocess.DEVNULL, check=True
            )

    def test_stops_after_three_noisy_attempts(self):
        noisy = {"faults": ["too noisy"]}
        with (
            tempfile.TemporaryDirectory() as work,
            patch.object(run, "attempt", return_value=noisy) as replay,
        ):
            folder = Path(work) / "case"
            result = run.paired(folder, ["stock", "prior"], {}, {}, {}, True)
            self.assertEqual(replay.call_count, 3)
            self.assertNotIn("matched_time", result)
            self.assertEqual(result["blocked"], "no clean batch")
            self.assertEqual(result, run.paired(folder, ["stock", "prior"], {}, {}, {}, False))
            (folder / "attempt-1.json").write_text('{"faults":[]}')
            with self.assertRaises(ValueError):
                run.paired(folder, ["stock", "prior"], {}, {}, {}, False)

    def test_phase_order_and_metadata(self):
        choices = ["stock", "align"]
        jobs = {n: job(".", "moving", n, 8, 96, 120, 0) for n in choices}
        observed = []

        def record(path, job, _):
            path.mkdir()
            observed.append((job["point"], dict(os.environ)))
            value = {"point": job["point"], "before": {}, "after": {}}
            run.campaign.write_json(path / "trial.json", value)
            return value

        def reduce(*args):
            if len(observed) == 10:
                return None
            return {"faults": []}

        with (
            tempfile.TemporaryDirectory() as work,
            patch.dict(os.environ, {}, clear=True),
            patch.object(run.native, "trial", side_effect=record),
            patch.object(run.host, "drift", return_value=[]),
            patch.object(run.native, "measure_attempt", side_effect=reduce),
        ):
            root = Path(work)
            self.assertEqual(run.attempt(root, 0, choices, jobs, jobs, {}, True), {"faults": []})
            self.assertEqual(
                [a for a, _ in observed],
                ["stock"] * 10 + [choices[int(s == "b")] for _, s in run.fronts.schedule()],
            )
            for arm, env in observed:
                self.assertEqual(env, jobs[arm]["experiment"])
            (root / "0-ab-1-b" / "policy.json").write_text("{}")
            with self.assertRaises(ValueError):
                run.attempt(root, 0, choices, jobs, jobs, {}, False)
