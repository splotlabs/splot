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

#[must_use]
#[cfg(test)]
pub(crate) fn quantizer_index(
    base_q_idx: u32,
    current_q_index: u32,
    segment_alt_q_active: bool,
    segment_alt_q_data: i32,
    delta_q_present: bool,
    ignore_delta_q: bool,
    bit_depth: BitDepth,
) -> u32 {
    let delta_q_applies = !ignore_delta_q && delta_q_present;
    if segment_alt_q_active {
        let base = if delta_q_applies {
            current_q_index
        } else {
            base_q_idx
        };
        let qindex = base.saturating_add_signed(segment_alt_q_data);
        qindex.min(max_quantizer_index(bit_depth))
    } else if delta_q_applies {
        current_q_index
    } else {
        base_q_idx
    }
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
    use super::quantizer_index as qindex;
    use super::*;

    #[test]
    fn max_quantizer_index_matches_table_6_3() {
        assert_eq!(max_quantizer_index(BitDepth::Eight), 255);
        assert_eq!(max_quantizer_index(BitDepth::Ten), 303);
    }

    #[test]
    fn qlookup_returns_table_for_small_q() {
        assert_eq!(qlookup(0), 64);
        assert_eq!(qlookup(1), 40);
        assert_eq!(qlookup(10), 52);
        assert_eq!(qlookup(24), 78);
    }

    #[test]
    fn qlookup_applies_shift_extension_for_large_q() {
        assert_eq!(qlookup(25), 80);
        assert_eq!(qlookup(49), 160);
        assert_eq!(qlookup(255), 61_440);
        assert_eq!(qlookup(303), 245_760);
    }

    #[test]
    fn qlookup_is_total_beyond_contract() {
        assert_eq!(qlookup(769), u32::MAX);
        assert_eq!(qlookup(u32::MAX), u32::MAX);
    }

    #[test]
    fn quantizer_value_uses_zero_index_special_case() {
        assert_eq!(quantizer_value(0, 0, BitDepth::Eight), 64);
        assert_eq!(quantizer_value(0, -255, BitDepth::Eight), 64);
        assert_eq!(quantizer_value(0, 3, BitDepth::Eight), qlookup(3));
    }

    #[test]
    fn quantizer_value_adds_delta_then_looks_up() {
        assert_eq!(quantizer_value(10, 0, BitDepth::Eight), qlookup(10));
        assert_eq!(quantizer_value(20, 5, BitDepth::Eight), qlookup(25));
    }

    #[test]
    fn quantizer_value_clamps_into_one_through_max_q() {
        assert_eq!(quantizer_value(5, -100, BitDepth::Eight), qlookup(1));
        assert_eq!(quantizer_value(255, 48, BitDepth::Eight), qlookup(255));
        assert_eq!(quantizer_value(255, 48, BitDepth::Ten), qlookup(303));
    }

    #[test]
    fn quantizer_value_is_panic_free_at_input_extremes() {
        assert_eq!(
            quantizer_value(u32::MAX, i32::MAX, BitDepth::Ten),
            qlookup(303)
        );
        assert_eq!(quantizer_value(1, i32::MIN, BitDepth::Eight), qlookup(1));
    }

    #[test]
    fn quantizer_index_baseline_returns_base_q_idx() {
        assert_eq!(qindex(40, 99, false, 0, false, false, BitDepth::Eight), 40);
        assert_eq!(qindex(40, 99, false, 0, true, true, BitDepth::Eight), 40);
    }

    #[test]
    fn quantizer_index_delta_q_returns_current_q_index() {
        assert_eq!(qindex(40, 99, false, 0, true, false, BitDepth::Eight), 99);
    }

    #[test]
    fn quantizer_index_segment_feature_uses_base_then_clips() {
        assert_eq!(qindex(40, 99, true, 5, false, false, BitDepth::Eight), 45);
        assert_eq!(qindex(40, 99, true, 5, true, false, BitDepth::Eight), 104);
        assert_eq!(qindex(40, 99, true, 5, true, true, BitDepth::Eight), 45);
    }

    #[test]
    fn quantizer_index_segment_feature_clips_both_bounds() {
        assert_eq!(qindex(10, 0, true, -255, false, false, BitDepth::Eight), 0);
        assert_eq!(
            qindex(255, 0, true, 255, false, false, BitDepth::Eight),
            255
        );
        assert_eq!(qindex(255, 0, true, 255, false, false, BitDepth::Ten), 303);
    }

    #[test]
    fn quantizer_index_is_panic_free_at_input_extremes() {
        assert_eq!(
            qindex(u32::MAX, 0, true, i32::MAX, false, false, BitDepth::Ten),
            303
        );
        assert_eq!(
            qindex(0, 0, true, i32::MIN, false, false, BitDepth::Eight),
            0
        );
    }

    #[test]
    fn dc_quantizer_selects_plane_delta() {
        let deltas = QuantizerDeltas {
            y_dc: 1,
            u_dc: 2,
            v_dc: 3,
            u_ac: 4,
            v_ac: 5,
        };
        assert_eq!(
            dc_quantizer(PlaneId::Y, 50, deltas, BitDepth::Eight),
            quantizer_value(50, 1, BitDepth::Eight)
        );
        assert_eq!(
            dc_quantizer(PlaneId::U, 50, deltas, BitDepth::Eight),
            quantizer_value(50, 2, BitDepth::Eight)
        );
        assert_eq!(
            dc_quantizer(PlaneId::V, 50, deltas, BitDepth::Eight),
            quantizer_value(50, 3, BitDepth::Eight)
        );
    }

    #[test]
    fn ac_quantizer_uses_zero_for_luma_and_delta_for_chroma() {
        let deltas = QuantizerDeltas {
            y_dc: 1,
            u_dc: 2,
            v_dc: 3,
            u_ac: 4,
            v_ac: 5,
        };
        assert_eq!(
            ac_quantizer(PlaneId::Y, 50, deltas, BitDepth::Eight),
            quantizer_value(50, 0, BitDepth::Eight)
        );
        assert_eq!(
            ac_quantizer(PlaneId::U, 50, deltas, BitDepth::Eight),
            quantizer_value(50, 4, BitDepth::Eight)
        );
        assert_eq!(
            ac_quantizer(PlaneId::V, 50, deltas, BitDepth::Eight),
            quantizer_value(50, 5, BitDepth::Eight)
        );
    }

    #[test]
    fn quantizer_composition_reaches_zero_index_special_case() {
        let deltas = QuantizerDeltas {
            y_dc: 0,
            u_dc: -10,
            v_dc: 0,
            u_ac: 0,
            v_ac: 0,
        };
        let q = qindex(0, 0, false, 0, false, false, BitDepth::Eight);
        assert_eq!(q, 0);
        assert_eq!(dc_quantizer(PlaneId::U, q, deltas, BitDepth::Eight), 64);
        assert_eq!(ac_quantizer(PlaneId::Y, q, deltas, BitDepth::Eight), 64);
    }
}
