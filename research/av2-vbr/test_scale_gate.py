# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import unittest

import scale_gate as gate


def record(i, half, full, split="cal"):
    return {
        "title": f"input-{i}",
        "split": split,
        "half_tv8": half,
        "half_tv_plan": half,
        "full_tv8": full,
        "full_tv_plan": full,
        **dict.fromkeys(gate.FIELDS, i),
    }


class ScaleTests(unittest.TestCase):
    def test_feature_evidence_is_depth_relative_and_starts_at_zero(self):
        def sample(scale):
            return gate.features(
                {
                    "display": 0,
                    "depth": 8 if scale == 1 else 10,
                    "raw_n": 10,
                    "raw_c": 40 * scale,
                    "raw_d": 64 * scale,
                    "raw_hi": 9,
                    "scaled_n": 8,
                    "scaled_c": 40 * scale,
                    "scaled_d": 40 * scale,
                    "scaled_hi": 4,
                }
            )

        self.assertEqual(sample(1), sample(4))
        self.assertEqual(sample(1)["curvature_loss"], 1)
        self.assertEqual(sample(1)["edge_loss"], 0.4)
        with self.assertRaises(ValueError):
            gate.features({"display": 1})
        with self.assertRaises(ValueError):
            gate.features({"display": 0, "depth": 8, "raw_n": 0, "raw_d": 0})

    def test_first_frame_exchange_does_not_consult_validation(self):
        cal = [record(i, 0.2, 0.9 if i < 2 else 0.01) for i in range(4)]
        check = [record(i, 0.1, 0.35, "dev") for i in range(5, 9)]
        summary, selected = gate.validate(cal, check)
        self.assertEqual(selected, ("gradient", 0.5, 1))
        self.assertEqual(gate.side(check[0], selected), "full")
        self.assertEqual(gate.side(cal[1], selected), "half")
        self.assertEqual(gate.validate(cal, [record(7, 0.9, 0.0, "dev")])[1], selected)
        self.assertEqual(len([s for s in summary if s["split"].startswith("omit-")]), 8)
        with self.assertRaises(ValueError):
            gate.fit(check)
        with self.assertRaises(ValueError):
            gate.validate(cal, [record(1, 0.5, 0.05, "dev")])

    def test_aliases_are_grouped_and_ties_keep_half(self):
        cal = [record(i, 0.2, 0.2) for i in range(4)]
        self.assertEqual(gate.fit(cal), gate.HALF)
        rows = [record(1, 0.25, 0.5)] * 8 + [record(2, 0.75, 0.5)]
        self.assertEqual(gate.evaluate(rows, gate.HALF)["tv8"], 0.5)
        self.assertEqual(gate.evaluate(rows, ("contrast", 0.5, 1.5))["selected"], 0.5)
        with self.assertRaises(ValueError):
            gate.paired(rows, [])

    def test_unequal_final_demand_is_rejected(self):
        row = {
            "title": "T",
            "id": "a",
            "split": "cal",
            "display": 0,
            "depth": 8,
            "label": 47,
            "label_display": 0,
            "group": 0,
            "raw_n": 1,
            "raw_d": 3,
            "raw_c": 2,
            "raw_hi": 0,
        }
        for field in ("label", "group", "label_display", "raw_hi"):
            with self.assertRaisesRegex(ValueError, "different source or final label"):
                gate.paired([row], [row | {field: row[field] + 1}])
