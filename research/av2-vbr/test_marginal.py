# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


import math
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import marginal as m


class Transfers(unittest.TestCase):
    def test_pool_amplitudes_and_never_omit_unknown_frames(self):
        self.assertAlmostEqual(m.pooled([20, 40]), -20 * math.log10(0.055))
        for bad in ([], [20, math.inf], [math.nan, 0.0]):
            with self.assertRaises(ValueError):
                m.pooled(bad)

    def test_interpolate_in_log_rate_only_within_the_measured_domain(self):
        base = [{"actual_kbps": 2**i, "xpsnr_y": 10 + i, "xpsnr_611": 9 + i} for i in range(4)]
        for anchor in base:
            curve = m.residual(base, anchor)
            for axis in ("delta_xpsnr_y", "cubic_xpsnr_611"):
                self.assertAlmostEqual(curve[axis], 0)
        between = m.residual(base, {"actual_kbps": 2**1.5, "xpsnr_y": 12, "xpsnr_611": 10})
        self.assertAlmostEqual(between["delta_xpsnr_y"], 0.5)
        self.assertAlmostEqual(between["cubic_xpsnr_611"], -0.5)
        self.assertEqual(m.residual(base, {"actual_kbps": 9}), {"support": "outside"})
        for bad in (base[1:], base[::-1], base[:3] + [dict(base[3], xpsnr_611=9)]):
            with self.assertRaises(ValueError):
                m.residual(bad, base[1])

    def test_marginal_gain_accounts_for_different_group_lengths(self):
        rows = [
            {
                "title": "clip",
                "prefix_rate": i,
                "prefix_bits": 120 * i,
                "tail_bits": 5 * i,
                "prefix_y": i,
                "tail_y": i,
            }
            for i in range(1, 4)
        ]
        self.assertAlmostEqual(m.cost(rows, 1)["central_ratio"], 2)
        rows[-1]["prefix_bits"] = rows[1]["prefix_bits"]
        self.assertIsNone(m.cost(rows, 1)["right_ratio"])
        rows[0]["tail_bits"] = 20
        self.assertIsNone(m.cost(rows, 1)["left_ratio"])

    def test_log_interpolation_of_bursts_and_tails(self):
        points = [
            {
                "actual_kbps": 2**i,
                "xpsnr_y": 10 + i,
                "xpsnr_611": 9 + i,
                "worst_s_y": 8 + i,
                "last_s_y": 9 + i,
                "peak_bits": 80 * (i + 1),
                "p95_bits": 40 * (i + 1),
                "p95_jump_y": 3 - i * 0.25,
            }
            for i in range(7)
        ]
        x = dict(points[2], actual_kbps=2**1.5)
        z = m.residual(points, x)
        self.assertAlmostEqual(z["linear_xpsnr_y"], 0.5)
        self.assertAlmostEqual(z["delta_worst_s_y"], 0.5)
        self.assertAlmostEqual(z["delta_last_s_y"], 0.5)
        self.assertAlmostEqual(z["delta_p95_jump_y"], -0.125)
        self.assertAlmostEqual(z["ratio_peak_bits"], 1.2)
        self.assertAlmostEqual(z["ratio_p95_bits"], 1.2)
        with self.assertRaisesRegex(ValueError, "nonfinite"):
            m.residual(points, dict(x, last_s_y=math.inf))
        with self.assertRaisesRegex(ValueError, "zero packet"):
            m.residual([dict(r, peak_bits=0) for r in points], x)

    def test_only_exact_visible_key_boundary_is_accepted(self):
        with TemporaryDirectory() as target:
            path = Path(target) / "out.ivf"
            (path.parent / "packets.json").write_text('{"bits":[8,16],"pts":[0,1]}')
            row = {
                "fps": "30",
                "width": 16,
                "height": 16,
                "keys": [0, 120],
                "hidden_keys": [],
                "payload_bits": 24,
            }
            with patch.object(m, "ivf", return_value=([8, 16], [0, 1])):
                self.assertEqual(m.charges(path, row), [8, 16])
                for changed in ({"keys": [0, 121]}, {"hidden_keys": [120]}, {"payload_bits": 8}):
                    with self.assertRaises(ValueError):
                        m.charges(path, dict(row, **changed))
            with (
                patch.object(m, "ivf", return_value=([16, 8], [0, 1])),
                self.assertRaises(ValueError),
            ):
                m.charges(path, row)

    def test_splice_packets_and_scores_at_same_index(self):
        common = dict.fromkeys(
            (
                "input_sha256",
                "fps",
                "depth",
                "width",
                "height",
                "keys",
                "scorer_sha256",
                "frame_score_sha256",
                "avmdec_sha256",
                "exe_sha256",
            )
        )

        def source(token, code, identity=common):
            return identity, [code] * m.LENGTH, [token] * m.LENGTH, b"DKIF", token, token.lower()

        first, last = source(b"A", 1), source(b"B", 2)
        bits, scores, blob = m.joined(first, last)
        self.assertEqual(blob, b"DKIFAb")
        self.assertEqual(bits, [1] * 120 + [2] * 10)
        self.assertEqual(scores, [b"A"] * 120 + [b"B"] * 10)
        with self.assertRaises(ValueError):
            m.joined(first, source(b"B", 2, dict(common, fps="24000/1001")))
        with self.assertRaises(ValueError):
            m.joined(first, (*last[:3], b"bad", *last[4:]))

    def test_never_accept_truncated_or_overlong_decodes(self):
        with TemporaryDirectory() as work:
            path = Path(work) / "input.y4m"
            frames = b"YUV4MPEG2 W2 H2 F30:1 Ip C420jpeg\n" + (b"FRAME\n" + bytes(6)) * m.LENGTH
            path.write_bytes(frames)
            self.assertEqual(len(m.planes(path)), m.LENGTH)
            for changed in (frames[:-1], frames + b"\n"):
                path.write_bytes(changed)
                with self.assertRaises(ValueError):
                    m.planes(path)
