// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.14.2 dequantization quantizer functions.

use crate::{BitDepth, PlaneId};

#[rustfmt::skip]
const AC_QLOOKUP: [u16; 25] = [
    64, 40, 41, 43, 44, 45, 47, 48, 49, 51, 52,
    54, 55, 57, 59, 60, 62, 64, 66, 68, 70, 72,
    74, 76, 78,
];

const MAXQ_8_BITS: u32 = 255;
const MAXQ_OFFSET: u32 = 24;
const MAXQ_10_BITS: u32 = MAXQ_8_BITS + 2 * MAXQ_OFFSET;

/// Returns the AV2 § 6.4.1 Table 6.3 `MaxQ` for the active decoded bit depth.
#[must_use]
pub const fn max_quantizer_index(bit_depth: BitDepth) -> u32 {
    match bit_depth {
        BitDepth::Eight => MAXQ_8_BITS,
        BitDepth::Ten => MAXQ_10_BITS,
    }
}

fn qlookup(q: u32) -> u32 {
    if q < 25 {
        u32::from(AC_QLOOKUP[q as usize])
    } else {
        let index = ((q - 1) % 24 + 1) as usize;
        let shift = (q - 1) / 24;
        u32::from(AC_QLOOKUP[index])
            .checked_shl(shift)
            .unwrap_or(u32::MAX)
    }
}

/// AV2 § 7.14.2 `get_q( qindex, delta )`: a quantizer value for the active bit depth.
#[must_use]
pub fn quantizer_value(qindex: u32, delta: i32, bit_depth: BitDepth) -> u32 {
    if qindex == 0 && delta <= 0 {
        return u32::from(AC_QLOOKUP[0]);
    }
    let adjusted = qindex.saturating_add_signed(delta);
    qlookup(adjusted.clamp(1, max_quantizer_index(bit_depth)))
}

/// AV2 § 7.14.2 resolved per-plane DC and AC quantizer delta offsets.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct QuantizerDeltas {
    /// Y plane DC delta: `DeltaQYDc + BaseYDcDeltaQ`.
    pub y_dc: i32,
    /// U plane DC delta: `DeltaQUDc + BaseUVDcDeltaQ`.
    pub u_dc: i32,
    /// V plane DC delta: `DeltaQVDc + BaseUVDcDeltaQ`.
    pub v_dc: i32,
    /// U plane AC delta: `DeltaQUAc + BaseUVAcDeltaQ`.
    pub u_ac: i32,
    /// V plane AC delta: `DeltaQVAc + BaseUVAcDeltaQ`.
    pub v_ac: i32,
}

/// AV2 § 7.14.2 `get_dc_quant( plane )`: the DC quantizer value for a plane.
#[must_use]
pub fn dc_quantizer(
    plane: PlaneId,
    qindex: u32,
    deltas: QuantizerDeltas,
    bit_depth: BitDepth,
) -> u32 {
    let delta = match plane {
        PlaneId::Y => deltas.y_dc,
        PlaneId::U => deltas.u_dc,
        PlaneId::V => deltas.v_dc,
    };
    quantizer_value(qindex, delta, bit_depth)
}

/// AV2 § 7.14.2 `get_ac_quant( plane )`: the AC quantizer value for a plane.
#[must_use]
pub fn ac_quantizer(
    plane: PlaneId,
    qindex: u32,
    deltas: QuantizerDeltas,
    bit_depth: BitDepth,
) -> u32 {
    let delta = match plane {
        PlaneId::Y => 0,
        PlaneId::U => deltas.u_ac,
        PlaneId::V => deltas.v_ac,
    };
    quantizer_value(qindex, delta, bit_depth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use BitDepth::{Eight as B8, Ten as B10};

    fn qi(b: u32, cur: u32, seg: Option<i32>, dq: bool, ign: bool, bd: BitDepth) -> u32 {
        let base = if !ign && dq { cur } else { b };
        seg.map_or(base, |d| {
            base.saturating_add_signed(d).min(max_quantizer_index(bd))
        })
    }
    const D: QuantizerDeltas = QuantizerDeltas {
        y_dc: 1,
        u_dc: 2,
        v_dc: 3,
        u_ac: 4,
        v_ac: 5,
    };

    macro_rules! eq_test {
        ($($name:ident => $lhs:expr, $rhs:expr;)*) => {
            $(#[test] fn $name() { assert_eq!($lhs, $rhs); })*
        };
    }

    eq_test! {
        max_quantizer_index_matches_table_6_3 => [B8, B10].map(max_quantizer_index), [255, 303];
        qlookup_returns_table_for_small_q => [0, 1, 10, 24].map(qlookup), [64, 40, 52, 78];
        qlookup_applies_shift_extension_for_large_q => [25, 49, 255, 303].map(qlookup), [80, 160, 61_440, 245_760];
        qlookup_is_total_beyond_contract => [769, u32::MAX].map(qlookup), [u32::MAX; 2];
        quantizer_value_uses_zero_index_special_case => [0, -255, 3].map(|d| quantizer_value(0, d, B8)), [64, 64, qlookup(3)];
        quantizer_value_adds_delta_then_looks_up => [quantizer_value(10, 0, B8), quantizer_value(20, 5, B8)], [qlookup(10), qlookup(25)];
        quantizer_value_clamps_into_one_through_max_q => [quantizer_value(5, -100, B8), quantizer_value(255, 48, B8), quantizer_value(255, 48, B10)], [qlookup(1), qlookup(255), qlookup(303)];
        quantizer_value_is_panic_free_at_input_extremes => [quantizer_value(u32::MAX, i32::MAX, B10), quantizer_value(1, i32::MIN, B8)], [qlookup(303), qlookup(1)];
        quantizer_index_baseline_returns_base_q_idx => [qi(40, 99, None, false, false, B8), qi(40, 99, None, true, true, B8)], [40, 40];
        quantizer_index_delta_q_returns_current_q_index => qi(40, 99, None, true, false, B8), 99;
        quantizer_index_segment_feature_uses_base_then_clips => [qi(40, 99, Some(5), false, false, B8), qi(40, 99, Some(5), true, false, B8), qi(40, 99, Some(5), true, true, B8)], [45, 104, 45];
        quantizer_index_segment_feature_clips_both_bounds => [qi(10, 0, Some(-255), false, false, B8), qi(255, 0, Some(255), false, false, B8), qi(255, 0, Some(255), false, false, B10)], [0, 255, 303];
        quantizer_index_is_panic_free_at_input_extremes => [qi(u32::MAX, 0, Some(i32::MAX), false, false, B10), qi(0, 0, Some(i32::MIN), false, false, B8)], [303, 0];
        dc_quantizer_selects_plane_delta => [PlaneId::Y, PlaneId::U, PlaneId::V].map(|p| dc_quantizer(p, 50, D, B8)), [1, 2, 3].map(|d| quantizer_value(50, d, B8));
        ac_quantizer_uses_zero_for_luma_and_delta_for_chroma => [PlaneId::Y, PlaneId::U, PlaneId::V].map(|p| ac_quantizer(p, 50, D, B8)), [0, 4, 5].map(|d| quantizer_value(50, d, B8));
        quantizer_composition_reaches_zero_index_special_case => {
            let d = QuantizerDeltas { u_dc: -10, ..QuantizerDeltas::default() };
            let q = qi(0, 0, None, false, false, B8);
            (q, dc_quantizer(PlaneId::U, q, d, B8), ac_quantizer(PlaneId::Y, q, d, B8))
        }, (0, 64, 64);
    }
}
