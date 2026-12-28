# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Exercise diagnostic isolation, probe rejection and timing math with synthetic events."""

import sys
import unittest
from unittest.mock import patch

import events
import fronts
import instrument
import latency
from native import campaign, digest, load
from test_native import TimingFixture

LAUNCH = 1_800_000_000_000_000_000
CLOCK = {
    "epoch_ns": LAUNCH,
    "end_epoch_ns": LAUNCH + 3_000_100_000,
    "elapsed_ns": 3_000_100_000,
    "ticks_per_s": 100,
}
PROCESS = {"exit": 0, "wall_s": 3, "cpu_s": 1.8, "peak_kib": 100}
SPLIT = """analysis,1000000000,3,,
split,1010000000,ticks=80,,
resume,1020000000,,,
"""
TRACE = f"""event,at_ns,value,pts,bytes
start,0,{LAUNCH + 120_000_000},,
{SPLIT}packet,1100000000,,0,1
packet,1300000000,,1,1
packet,1900000000,,2,1
flush,1150000000,3,,
drained,2200000000,,,
writer,2400000000,,,
publish,2550000000,{LAUNCH + 2_670_000_000},,
cpu,2550000000,ticks=175,,
backend,2550000000,avx2,,
"""
DRIVER = """    let denoise_active = req.denoise_noise_level.is_some();
        config.first_pass = first_pass(req, &config, limit, frames, on_event)?;
    let mut encoder = ctx(Encoder::new(config.clone()), || {
        on_event(EncodeEvent::Packet(packet));
    encoder.flush().map_err(|e| e.to_string())?;
    let mut output = match writer {
    ctx(pending.publish(output.get_mut()), || {
    })
}

fn first_pass(
"""


class PatchTests(unittest.TestCase):
    def test_driver_order_and_isolation(self):
        for config in ("config", "setup"):
            source = DRIVER.replace("config.first_pass", f"{config}.first_pass")
            source = source.replace(
                "    let mut encoder", "        input.rewind()?;\n    let mut encoder"
            )
            updated = instrument.patch_driver(source)
            self.assertIn(f"{config}.first_pass.len()", updated)
            self.assertLess(updated.index("trace_analysis = Some"), updated.index("input.rewind"))
            self.assertLess(updated.index("input.rewind"), updated.index("let trace_split"))
            self.assertLess(
                updated.index("trace_packets.push"), updated.index("on_event(EncodeEvent")
            )
            self.assertLess(
                updated.index("pending.publish"), updated.index('File::create_new("latency.csv")')
            )
            self.assertIn(f"const TRACE_CAP: usize = {instrument.CAP:_};", updated)
            with self.assertRaisesRegex(ValueError, "already"):
                instrument.patch_driver(updated)

    def test_missing_duplicate_reordered_anchors(self):
        for source in (
            DRIVER * 2,
            DRIVER.replace("encoder.flush()", "encoder.flush_later()"),
            DRIVER.replace("config.first_pass", "lost.first_pass"),
            DRIVER.replace("    let mut encoder", "    let mut missing"),
            DRIVER.replace("fn first_pass(", "fn unrelated("),
        ):
            with self.assertRaises(ValueError):
                instrument.patch_driver(source)

    def test_cpu_units(self):
        self.assertEqual(events.cpu("ticks=512", 128), (4, 1 / 128))
        self.assertEqual(events.cpu("ps=6:03.45", 100), (363.45, 0.01))
        self.assertEqual(events.cpu("ps=1-02:00:00", 100), (93600, 1))
        self.assertEqual(events.cpu("unavailable", 100), (None, None))
        for value in ("ps=3:60", "ticks=-1", "ps=na", "ticks=NaN"):
            with self.assertRaises(ValueError):
                events.cpu(value, 100)


class ProbeTests(TimingFixture):
    def setUp(self):
        super().setUp()
        self.folder = self.root / "a"
        self.job, self.score = latency.recorded_point(self.folder)
        probe = self.root / "probe"
        probe.write_bytes(b"synthetic executable identity only")
        self.probe = {
            "probe": str(probe),
            "exe_sha256": self.exe,
            "instrumented_exe_sha256": digest(probe),
            "revision": "1" * 40,
        }

    def reduce(self, text=TRACE, score=None, clock=CLOCK):
        trace = self.root / "fixture.csv"
        trace.write_text(text)
        return events.reduce_trace(
            trace, score or self.score, self.folder / "out.ivf", clock, PROCESS
        )

    def fake(self, cmd, folder, name, timeout, cpus):
        self.assertEqual(cmd[0], self.probe["probe"])
        self.assertIn("--two-pass", cmd)
        self.assertEqual(cmd[cmd.index("--progress") + 1], "off")
        self.assertEqual(cpus, [0])
        proc = dict(PROCESS, argv=["taskset", "-c", "0"] + cmd)
        campaign.write_json(folder / f"{name}.json", proc)
        (folder / "latency.csv").write_text(TRACE)
        (folder / "out.ivf").write_bytes(self.ivf)
        return proc

    def execute(self, runner):
        with (
            patch.object(campaign, "run", side_effect=runner),
            patch.object(latency.host, "conditions", return_value={"ac": True}),
            patch.object(latency.os, "sysconf", return_value=100),
            patch.object(latency, "time") as clock,
        ):
            clock.monotonic_ns.side_effect = [0, CLOCK["elapsed_ns"]] * 4
            clock.time_ns.side_effect = [LAUNCH, CLOCK["end_epoch_ns"]] * 4
            return latency.diagnose(self.folder, self.job, self.score, self.probe, self.info)

    def test_split_drain_packet_tail_and_one_pass(self):
        values = self.reduce()
        self.assertEqual(values["first_packet_s"], 1.22)
        self.assertEqual(values["p99_packet_interval_s"], 0.6)
        self.assertEqual(values["drain_s"], 1.4)
        self.assertEqual(values["flush_to_eos_s"], 1.05)
        self.assertEqual(values["pass1_wall_s"], 1.13)
        self.assertEqual(values["pass2_wall_s"], 1.54)
        self.assertEqual(values["pass1_cpu_s"], 0.8)
        self.assertAlmostEqual(values["pass2_cpu_s"], 0.95)
        self.assertEqual(values["rewind_and_setup_s"], 0.01)
        self.assertEqual(values["split_probe_s"], 0.01)
        sole = self.reduce(TRACE.replace(SPLIT, ""), dict(self.score, passes=1))
        self.assertEqual((sole["pass1_wall_s"], sole["pass1_cpu_s"]), (0, 0))
        self.assertEqual((sole["pass2_wall_s"], sole["pass2_cpu_s"]), (2.67, 1.75))

    def test_stale_malformed_or_incomplete_events(self):
        for old, new in (
            ("analysis,1000000000,3", "analysis,1000000000,4"),
            ("packet,1300000000", "packet,900000000"),
            (",,1,1", ",,2,1"),
            (",,1,1", ",,1,5"),
            ("ticks=80", "ticks=181"),
            ("ticks=175", "ticks=330"),
            ("avx2", "unknown"),
            ("flush,115", "flush,-1"),
            (SPLIT, ""),
        ):
            with self.subTest(old=old), self.assertRaises(ValueError):
                self.reduce(TRACE.replace(old, new))
        with self.assertRaisesRegex(ValueError, "event budget"):
            self.reduce(score=dict(self.score, frames=events.CAP + 1))
        with self.assertRaisesRegex(ValueError, "clock"):
            self.reduce(clock=dict(CLOCK, elapsed_ns=1))
        with self.assertRaisesRegex(ValueError, "trailing"):
            self.reduce(TRACE + "unexpected,1,,,\n")

    def test_omissions_and_noise_visible(self):
        sample = self.reduce(TRACE.replace("ticks=80", "unavailable"))
        self.assertNotIn("pass1_cpu_s", sample)
        self.assertNotIn("pass2_cpu_s", sample)
        summary = events.summarize(
            self.score, [sample, sample, sample, dict(sample, first_packet_s=2)]
        )
        self.assertEqual(summary["first_packet_s"], 1.22)
        _, gaps = fronts.diagnostic(self.score, summary)
        self.assertIn("missing pass2_cpu_s", gaps)
        self.assertTrue(any("spread" in item for item in gaps))
        with self.assertRaisesRegex(ValueError, "unstable SIMD"):
            events.summarize(
                self.score, [sample, sample, sample, dict(sample, runtime_simd="scalar")]
            )

    def test_success_and_replay_stale_files_or_corruption(self):
        receipt = self.execute(self.fake)
        self.assertEqual(receipt, latency.replay(self.folder, self.job, self.score))
        self.assertEqual(receipt["first_packet_s"], 1.22)
        self.assertEqual(len(receipt["trials"]), 4)
        self.assertFalse(any((self.folder / "latency.raw").glob("*/out.ivf")))
        self.assertEqual(latency.recorded_point(self.folder)[1]["diagnostic"], receipt)
        with self.assertRaisesRegex(ValueError, "stale"):
            self.execute(self.fake)
        path = self.folder / "latency.json"
        campaign.write_json(path, dict(receipt, first_packet_s=0.1))
        with self.assertRaisesRegex(ValueError, "disagrees"):
            latency.recorded_point(self.folder)
        campaign.write_json(path, receipt)
        (self.folder / "latency.raw/trial-2/latency.csv").write_text("stale")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            latency.replay(self.folder, self.job, self.score)
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            latency.recorded_point(self.folder)

    def test_aborted_probe_preserves_diagnostics(self):
        with self.assertRaisesRegex(ValueError, "interrupted"):
            self.execute(ValueError("interrupted"))
        self.assertFalse((self.folder / "latency.json").exists())
        self.assertIn("interrupted", load(self.folder / "latency.raw/warmup/trial.json")["error"])
        self.assertFalse((self.folder / "latency.raw/trial-1").exists())

    def test_mismatched_ivf_preserves_failure(self):
        def changed(cmd, folder, *args):
            proc = self.fake(cmd, folder, *args)
            (folder / "out.ivf").write_bytes(b"changed")
            return proc

        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.execute(changed)
        self.assertFalse((self.folder / "latency.json").exists())
        self.assertEqual((self.folder / "latency.raw/warmup/out.ivf").read_bytes(), b"changed")

    def test_wrong_probe_or_stale_scored_invocation(self):
        with self.assertRaisesRegex(ValueError, "revision"):
            latency.command(self.job, self.score, dict(self.probe, exe_sha256="changed"))
        with self.assertRaisesRegex(ValueError, "revision"):
            latency.command(self.job, dict(self.score, source_sha="2" * 40), self.probe)
        stale = self.folder / "encode1.json"
        campaign.write_json(stale, dict(load(stale), exit=1))
        with self.assertRaisesRegex(ValueError, "process receipt"):
            latency.recorded_point(self.folder)

    def test_check_only(self):
        with (
            patch.object(latency.host, "inventory", return_value=self.info),
            patch.object(sys, "argv", ["latency.py", str(self.folder), "--check-only"]),
            patch.object(campaign, "run") as process,
        ):
            latency.main()
            process.assert_not_called()
        self.assertFalse((self.folder / "latency.raw").exists())

    def test_quiet_development_command_needs_a_full_probe(self):
        request = self.folder / "requested.json"
        campaign.write_json(request, dict(load(request), audit=False))
        path = self.folder / "scored.json"
        data = dict(load(path), audit=False)
        argv = data["processes"][0]["argv"]
        argv[argv.index("--progress") + 1] = "off"
        campaign.write_json(path, data)
        campaign.write_json(self.folder / "encode1.json", data["processes"][0])
        (self.folder / "encode1.stderr").write_text("")
        self.job, self.score = latency.recorded_point(self.folder)
        with self.assertRaisesRegex(ValueError, "both pass logs"):
            latency.native.verify_score(self.folder, self.job, {}, self.exe, {})
        self.assertEqual(self.execute(self.fake)["pass1_wall_s"], 1.13)
