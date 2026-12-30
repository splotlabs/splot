// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fixed-point log-space predictor helpers for hierarchical rate control.

use splot_recon::{BitDepth, quantizer_value};

/// Fractional `round(65536 * 2^(i / 256))` LUT for `i in 0..256`.
#[rustfmt::skip]
const EXP2_FRAC_Q16: [u32; 256] = [
    65536, 65714, 65892, 66071, 66250, 66429, 66609, 66790,
    66971, 67153, 67335, 67517, 67700, 67884, 68068, 68252,
    68438, 68623, 68809, 68996, 69183, 69370, 69558, 69747,
    69936, 70126, 70316, 70507, 70698, 70889, 71082, 71274,
    71468, 71661, 71856, 72050, 72246, 72442, 72638, 72835,
    73032, 73230, 73429, 73628, 73828, 74028, 74229, 74430,
    74632, 74834, 75037, 75240, 75444, 75649, 75854, 76060,
    76266, 76473, 76680, 76888, 77096, 77305, 77515, 77725,
    77936, 78147, 78359, 78572, 78785, 78998, 79212, 79427,
    79642, 79858, 80075, 80292, 80510, 80728, 80947, 81166,
    81386, 81607, 81828, 82050, 82273, 82496, 82719, 82944,
    83169, 83394, 83620, 83847, 84074, 84302, 84531, 84760,
    84990, 85220, 85451, 85683, 85915, 86148, 86382, 86616,
    86851, 87086, 87322, 87559, 87796, 88034, 88273, 88513,
    88752, 88993, 89234, 89476, 89719, 89962, 90206, 90451,
    90696, 90942, 91188, 91436, 91684, 91932, 92181, 92431,
    92682, 92933, 93185, 93438, 93691, 93945, 94200, 94455,
    94711, 94968, 95226, 95484, 95743, 96002, 96263, 96524,
    96785, 97048, 97311, 97575, 97839, 98104, 98370, 98637,
    98905, 99173, 99442, 99711, 99982, 100_253, 100_524, 100_797,
    101_070, 101_344, 101_619, 101_895, 102_171, 102_448, 102_726, 103_004,
    103_283, 103_564, 103_844, 104_126, 104_408, 104_691, 104_975, 105_260,
    105_545, 105_831, 106_118, 106_406, 106_694, 106_984, 107_274, 107_565,
    107_856, 108_149, 108_442, 108_736, 109_031, 109_326, 109_623, 109_920,
    110_218, 110_517, 110_816, 111_117, 111_418, 111_720, 112_023, 112_327,
    112_631, 112_937, 113_243, 113_550, 113_858, 114_167, 114_476, 114_787,
    115_098, 115_410, 115_723, 116_036, 116_351, 116_667, 116_983, 117_300,
    117_618, 117_937, 118_257, 118_577, 118_899, 119_221, 119_544, 119_869,
    120_194, 120_519, 120_846, 121_174, 121_502, 121_832, 122_162, 122_493,
    122_825, 123_158, 123_492, 123_827, 124_163, 124_500, 124_837, 125_176,
    125_515, 125_855, 126_197, 126_539, 126_882, 127_226, 127_571, 127_917,
    128_263, 128_611, 128_960, 129_310, 129_660, 130_012, 130_364, 130_718,
];

/// Kalman prior variance in Q16 (`1.0`).
pub(super) const KALMAN_P0_Q16: u32 = 65_536;
/// Kalman process noise per coded frame in Q16 (`0.02`).
const KALMAN_Q_Q16: u64 = 1_311;
/// Kalman observation noise variance in Q16 (`0.60`).
pub(super) const KALMAN_R_OBS_Q16: u64 = 39_322;
/// Residual smoothing floor in bits (`eps = 64`).
const RESIDUAL_EPS_BITS: u64 = 64;
/// Log-residual clamp for `kalman_plain` in Q8 (`E = 2.0` octaves).
const KALMAN_BOUND_Q8: i64 = 512;

/// `log2(x)` in Q8, linear between powers of two; `0` for `x <= 1`.
pub(super) fn log2_q8(x: u64) -> i64 {
    let k = x.max(1).ilog2();
    let mantissa = if k >= 8 { x >> (k - 8) } else { x << (8 - k) };
    i64::from(k) * 256 + (mantissa & 0xff) as i64
}

/// Fixed-point `2^(delta_q8 / 256)` in Q16, clamped to `[1, u64::MAX]`.
pub(super) fn exp2_q16(delta_q8: i64) -> u64 {
    let clamped = delta_q8.clamp(-4096, 4096);
    let whole = clamped.div_euclid(256);
    let frac = clamped.rem_euclid(256) as usize;
    let base = u64::from(EXP2_FRAC_Q16[frac]);
    if whole >= 0 {
        base.checked_shl(whole as u32).unwrap_or(u64::MAX)
    } else {
        (base >> ((-whole) as u32)).max(1)
    }
}

/// Fixed-point Kalman log-space update (`Q = 0.02`, `R_obs = 0.60`, `E = 2.0`, `eps = 64`).
pub(super) fn kalman_log_update(
    k_old: u64,
    var_q16: &mut u32,
    actual_bits: u64,
    pred_bits: u64,
) -> u64 {
    let e_q8 = log2_q8(actual_bits.saturating_add(RESIDUAL_EPS_BITS))
        - log2_q8(pred_bits.saturating_add(RESIDUAL_EPS_BITS));
    let p_pred = u64::from(*var_q16).saturating_add(KALMAN_Q_Q16);
    let gain_q16 = (p_pred << 16) / (p_pred + KALMAN_R_OBS_Q16);
    let delta_q8 = (i64::try_from(gain_q16).unwrap_or(65_536)
        * e_q8.clamp(-KALMAN_BOUND_Q8, KALMAN_BOUND_Q8))
        >> 16;
    *var_q16 = (((65_536 - gain_q16) * p_pred) >> 16) as u32;
    let scaled = (u128::from(k_old) * u128::from(exp2_q16(delta_q8))) >> 16;
    u64::try_from(scaled).unwrap_or(u64::MAX).max(1)
}

/// Square-root step divisor for screen keys and still pages.
pub(super) fn screen_divisor(qindex: u16, bit_depth: BitDepth) -> u64 {
    let step = u64::from(quantizer_value(u32::from(qindex), 0, bit_depth));
    (step << 16).isqrt()
}
