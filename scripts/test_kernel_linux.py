# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import os
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

import kernel_linux as linux


def perf_sample(cycles=800, instructions=600, pmu="cpu_core", percent="100.00"):
    return (f"{cycles};;{pmu}/cycles/u;129930;{percent};;\n"
            f"{instructions};;{pmu}/instructions/u;129930;{percent};0.75;insn per cycle\n")


class PlacementTests(unittest.TestCase):
    def setUp(self):
        self.files = {
            linux.CPU_ROOT / "online": "0,4-5,8,11-12,15",
            linux.PMU_ROOT / "cpu_core/cpus": "0,4,8,12-13",
            linux.PMU_ROOT / "cpu_atom/cpus": "5,11,15",
            linux.CPU_ROOT / "cpu8/topology/core_id": "4",
            linux.CPU_ROOT / "cpu8/topology/physical_package_id": "0",
            linux.CPU_ROOT / "cpu8/topology/thread_siblings_list": "4,8",
            linux.CPU_ROOT / "cpu15/topology/core_id": "8",
            linux.CPU_ROOT / "cpu15/topology/physical_package_id": "0",
            linux.CPU_ROOT / "cpu15/topology/thread_siblings_list": "15",
            Path("/proc/cpuinfo"): ("processor: 8\nmodel name: Intel Core i7-12700H\nflags: fma avx2 avx512f"
                                    "\n\nprocessor: 15\nmodel name: Intel Core i7-12700H\nflags: fma avx2"),
        }
        read = patch.object(linux, "read", side_effect=self.files.get)
        affinity = patch.object(linux.os, "sched_getaffinity", return_value={8, 13, 15}, create=True)
        self.addCleanup(read.stop)
        self.addCleanup(affinity.stop)
        read.start()
        affinity.start()

    def test_sparse_cpu_list(self):
        self.assertEqual(linux.cpu_list("0,4-5,8,11-12,15"), {0, 4, 5, 8, 11, 12, 15})
        for value in ("1,", "5-4", "1-2-3", "-3"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                linux.cpu_list(value)

    def test_allowed_online_intersection_and_core_classes(self):
        host = linux.preflight("p")
        self.assertEqual(host["cpu_model"], ["Intel Core i7-12700H"])
        self.assertEqual(host["available_features"], ["avx2", "fma"])
        self.assertEqual(host["allowed_cpus"], [8, 13, 15])
        self.assertEqual(host["eligible_cpus"], {"p": [8], "e": [15]})
        self.assertEqual(host["placement"]["cpu"], 8)
        self.assertEqual(host["placement"]["core_id"], 4)
        self.assertEqual(host["placement"]["smt_siblings"], [4, 8])
        self.assertEqual(linux.preflight("e")["placement"]["cpu"], 15)

    def test_invalid_override_or_class_remains_unpinned(self):
        for core_class, cpu in (("p", 0), ("p", 15), ("p", 13), ("bad", 8), (None, 8)):
            with self.subTest(core_class=core_class, cpu=cpu):
                host = linux.preflight(core_class, cpu)
                self.assertEqual(host["placement"]["status"], "unknown")
                self.assertTrue(host["warnings"])
                self.assertEqual(linux.pin_options(host), {})
                self.assertEqual(linux.perf_setup(host)["status"], "unavailable")

    def test_missing_and_overlapping_topology(self):
        source = linux.PMU_ROOT / "cpu_core/cpus"
        for value in (None, "8,15"):
            with self.subTest(value=value):
                self.files[source] = value
                self.assertEqual(linux.preflight("p")["placement"]["status"], "unknown")

    def test_activity_warns_on_sibling_load_and_throttling(self):
        host = linux.preflight("p")
        before = {"cpu": 8, "smt_siblings": [4, 8], "power": {"thermal_throttle": {"core_throttle_count": 1}},
                  "jiffies": {"cpu4": [0] * 8}}
        after = {"power": {"thermal_throttle": {"core_throttle_count": 2}},
                 "jiffies": {"cpu4": [3, 0, 0, 1, 0, 0, 0, 0]}}
        with patch.object(linux, "activity_start", return_value=after):
            activity = linux.activity_end(host, before)
        self.assertEqual(activity["busy_percent"], {"cpu4": 75.0})
        self.assertEqual(activity["throttle_count_delta"], {"core_throttle_count": 1})
        self.assertEqual(len(activity["warnings"]), 2)

    def test_activity_uses_inherited_single_cpu_without_qualifying_placement(self):
        with patch.object(linux.os, "sched_getaffinity", return_value={8}):
            host = linux.preflight()
        idle = [0] * 8
        busy = [1, 0, 0, 0, 0, 0, 0, 0]
        with patch.object(linux, "cpu_snapshot", side_effect=[{"cpu4": idle, "cpu8": idle},
                                                            {"cpu4": busy, "cpu8": busy}]):
            activity = linux.activity_end(host, linux.activity_start(host))
        self.assertEqual(host["placement"]["status"], "unrequested")
        self.assertEqual(linux.pin_options(host), {})
        self.assertEqual(activity["cpu"], 8)
        self.assertEqual(activity["smt_siblings"], [4, 8])
        self.assertEqual(activity["busy_percent"], {"cpu4": 100, "cpu8": 100})


class AffinityTests(unittest.TestCase):
    @unittest.skipUnless(hasattr(os, "sched_getaffinity"), "Requires Linux process affinity")
    def test_child_pin_preserves_parent_affinity(self):
        allowed = os.sched_getaffinity(0)
        cpu = min(allowed)
        host = {"placement": {"status": "selected", "cpu": cpu}}
        child = subprocess.check_output(
            [sys.executable, "-c", "import os; print(sorted(os.sched_getaffinity(0)))"],
            text=True, **linux.pin_options(host),
        )
        self.assertEqual(child.strip(), str([cpu]))
        self.assertEqual(os.sched_getaffinity(0), allowed)


class PerfTests(unittest.TestCase):
    setup = {"status": "ready", "pmu": "cpu_core", "executable": "/usr/bin/perf",
             "events": ["cpu_core/cycles/u", "cpu_core/instructions/u"]}
    host = {"placement": {"status": "selected", "cpu": 8, "core_class": "p"}}

    def test_counters_and_deltas(self):
        for pmu in linux.PMUS.values():
            with self.subTest(pmu=pmu):
                first = linux.parse_perf(perf_sample(pmu=pmu), pmu)
                second = linux.parse_perf(perf_sample(1600, 1100, pmu), pmu)
                self.assertEqual(first["events"]["cycles"]["running_ns"], 129930)
                self.assertEqual(first["events"]["cycles"]["running_percent"], 100)
                self.assertEqual(linux.counter_delta(first, second, 100), {
                    "status": "ok", "cycles_per_call": 8.0, "instructions_per_call": 5.0, "ipc": 0.625,
                })
                self.assertEqual(linux.counter_delta(second, first, 100)["status"], "invalid")

    def test_mixed_wrong_and_duplicate_pmu_events(self):
        p = perf_sample()
        e = perf_sample(pmu="cpu_atom")
        for value in (p + e, e, p + p, p.replace("instructions/u", "instructions/")):
            with self.subTest(value=value):
                self.assertEqual(linux.parse_perf(value, "cpu_core")["status"], "invalid")

    def test_multiplexed_unmatched_or_zero_events(self):
        partial = perf_sample(percent="99.00")
        mismatched = perf_sample().replace("129930;100.00;;", "122000;100.00;;")
        for value in (partial, mismatched, perf_sample(0, 0), perf_sample(instructions=0)):
            with self.subTest(value=value):
                self.assertEqual(linux.parse_perf(value, "cpu_core")["status"], "invalid")

    def test_missing_unavailable_or_restricted_events(self):
        for count in ("<not supported>", "<not counted>"):
            with self.subTest(count=count):
                record = linux.parse_perf(perf_sample(cycles=count), "cpu_core")
                self.assertEqual(record["status"], "unavailable")
                self.assertIsNone(record["events"]["cycles"]["count"])
        child = subprocess.CompletedProcess([], 255, "", "No permission to enable cycles event.")
        selector = "an exact test with spaces; one argument"
        with patch.object(linux.subprocess, "run", return_value=child) as run:
            process, record = linux.collect(["/release/kernel", selector, "--exact"], {}, self.host, self.setup)
        command = run.call_args.args[0]
        self.assertEqual(command[-5:], ["{cpu_core/cycles/u,cpu_core/instructions/u}", "--",
                                       "/release/kernel", selector, "--exact"])
        self.assertIs(run.call_args.kwargs["shell"], False)
        self.assertIsNone(process)
        self.assertIn("denied access", record["reason"])
        self.assertIn("No permission", record["diagnostics"])
        with patch.object(linux.shutil, "which", return_value=None):
            missing = linux.perf_setup(self.host)
        self.assertEqual(linux.collect([], {}, self.host, missing), (None, missing))

    def test_perf_version_uses_only_the_selected_executable(self):
        executable = "/local tools/perf"
        child = subprocess.CompletedProcess([], 0, "perf version 6.12.0\n", "")
        with (patch.object(linux.shutil, "which", return_value=executable),
              patch.object(linux.subprocess, "run", return_value=child) as run):
            setup = linux.perf_setup(self.host)
        self.assertEqual(setup["version"], "perf version 6.12.0")
        self.assertEqual(run.call_args.args[0], [executable, "--version"])
        self.assertIs(run.call_args.kwargs["shell"], False)

    def test_perf_log_excludes_child_diagnostics(self):
        sample = perf_sample()
        child = subprocess.CompletedProcess([], 0, "running 1 test\n", "child;warning;detail;1;100\n")

        def stat(command, *, pass_fds, **_):
            self.assertEqual(command[command.index("--log-fd") + 1], str(pass_fds[0]))
            with os.fdopen(os.dup(pass_fds[0]), "w") as log:
                log.write(sample)
            return child

        with patch.object(linux.subprocess, "run", side_effect=stat):
            process, record = linux.collect(["/release/kernel"], {}, self.host, self.setup)
        self.assertIs(process, child)
        self.assertEqual(record["status"], "ok")
        self.assertEqual(record["raw"], sample)

    def test_failed_libtest_preserves_exit_and_output(self):
        child = subprocess.CompletedProcess([], 101, "\nrunning 1 test\ntest fixture ... FAILED\n", "panic")
        with patch.object(linux.subprocess, "run", return_value=child):
            process, record = linux.collect(["/release/kernel"], {}, self.host, self.setup)
        self.assertIs(process, child)
        self.assertEqual(record["status"], "invalid")
        self.assertEqual(record["exit_status"], 101)


if __name__ == "__main__":
    unittest.main()
