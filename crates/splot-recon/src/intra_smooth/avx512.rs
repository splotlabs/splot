// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 10-bit smooth intra prediction kernels (`width >= 32`).

use core::arch::x86_64::{
    __m512i, _mm512_add_epi16, _mm512_avg_epu16, _mm512_mulhrs_epi16, _mm512_set1_epi16,
    _mm512_sub_epi16,
};

use super::{IntraSmoothMode, LANE_LEN, MAX_SMOOTH_SIDE, MULHRS_TABLES, smooth_tables};
use crate::IntraRectBlockSize;
use crate::avx512_v4::{load_u16x32, store_u16x32};

#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "register-resident smooth vectors"
)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn eval_mode(
    mode: IntraSmoothMode,
    top: __m512i,
    bottom: __m512i,
    v_far: __m512i,
    v_blend: __m512i,
    left: __m512i,
    right: __m512i,
    h_far: __m512i,
    h_blend: __m512i,
) -> __m512i {
    match mode {
        IntraSmoothMode::SmoothVertical => {
            let pred = _mm512_add_epi16(
                bottom,
                _mm512_mulhrs_epi16(_mm512_sub_epi16(top, bottom), v_far),
            );
            _mm512_add_epi16(
                pred,
                _mm512_mulhrs_epi16(_mm512_sub_epi16(top, pred), v_blend),
            )
        }
        IntraSmoothMode::SmoothHorizontal => {
            let pred = _mm512_add_epi16(
                right,
                _mm512_mulhrs_epi16(_mm512_sub_epi16(left, right), h_far),
            );
            _mm512_add_epi16(
                pred,
                _mm512_mulhrs_epi16(_mm512_sub_epi16(left, pred), h_blend),
            )
        }
        IntraSmoothMode::Smooth => {
            let pv = _mm512_add_epi16(
                bottom,
                _mm512_mulhrs_epi16(_mm512_sub_epi16(top, bottom), v_far),
            );
            let v = _mm512_add_epi16(pv, _mm512_mulhrs_epi16(_mm512_sub_epi16(top, pv), v_blend));
            let ph = _mm512_add_epi16(
                right,
                _mm512_mulhrs_epi16(_mm512_sub_epi16(left, right), h_far),
            );
            let h = _mm512_add_epi16(ph, _mm512_mulhrs_epi16(_mm512_sub_epi16(left, ph), h_blend));
            _mm512_avg_epu16(v, h)
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn smooth_u16_mode_v4<const MODE: u8>(
    size: IntraRectBlockSize,
    corners: [u16; 2],
    left: &[u16; LANE_LEN],
    above: &[u16],
    output: &mut [u16],
    stride: usize,
) {
    let mode = match MODE {
        0 => IntraSmoothMode::Smooth,
        1 => IntraSmoothMode::SmoothVertical,
        _ => IntraSmoothMode::SmoothHorizontal,
    };
    let width = size.width().min(MAX_SMOOTH_SIDE);
    let height = size.height().min(MAX_SMOOTH_SIDE);
    let [[h_far, _, h_blend], [v_far, _, v_blend]] = smooth_tables(size, &MULHRS_TABLES);
    let right = _mm512_set1_epi16(corners[0] as i16);
    let bottom = _mm512_set1_epi16(corners[1] as i16);
    let mut chunk = 0;
    while chunk < width {
        let Some(ab_chunk) = above.get(chunk..).and_then(<[u16]>::first_chunk::<32>) else {
            break;
        };
        let Some(hf_chunk) = h_far.get(chunk..).and_then(<[u16]>::first_chunk::<32>) else {
            break;
        };
        let Some(hb_chunk) = h_blend.get(chunk..).and_then(<[u16]>::first_chunk::<32>) else {
            break;
        };
        let top = load_u16x32(ab_chunk);
        let far = load_u16x32(hf_chunk);
        let s_left = load_u16x32(hb_chunk);
        for row in 0..height {
            let vf = _mm512_set1_epi16(v_far[row] as i16);
            let vb = _mm512_set1_epi16(v_blend[row] as i16);
            let lv = _mm512_set1_epi16(left[row] as i16);
            let val = eval_mode(mode, top, bottom, vf, vb, lv, right, far, s_left);
            if let Some(dst) = output
                .get_mut(row * stride + chunk..)
                .and_then(<[u16]>::first_chunk_mut::<32>)
            {
                store_u16x32(dst, val);
            }
        }
        chunk += 32;
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn smooth_u16_v4(
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    corners: [u16; 2],
    left: &[u16; LANE_LEN],
    above: &[u16],
    output: &mut [u16],
    stride: usize,
) {
    match mode {
        IntraSmoothMode::Smooth => {
            smooth_u16_mode_v4::<0>(size, corners, left, above, output, stride);
        }
        IntraSmoothMode::SmoothVertical => {
            smooth_u16_mode_v4::<1>(size, corners, left, above, output, stride);
        }
        IntraSmoothMode::SmoothHorizontal => {
            smooth_u16_mode_v4::<2>(size, corners, left, above, output, stride);
        }
    }
}
