// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AArch64 NEON smooth intra prediction kernels.

#![expect(clippy::inline_always, reason = "hot NEON smooth intra helpers")]

use core::arch::aarch64::{
    int16x4_t, int16x8_t, uint8x16_t, vaddq_s16, vcombine_s16, vcombine_u8, vdup_n_u32,
    vdupq_lane_s16, vdupq_n_s16, vget_lane_u32, vget_lane_u64, vget_low_s16, vget_low_u8,
    vmovl_high_u8, vmovl_u8, vmovn_u16, vqrdmulhq_lane_s16, vqrdmulhq_s16, vqtbl1q_u8,
    vreinterpret_u8_u32, vreinterpret_u32_u8, vreinterpret_u64_u8, vreinterpretq_s16_u8,
    vreinterpretq_s16_u16, vreinterpretq_u8_s16, vreinterpretq_u16_s16, vrhaddq_u16, vsub_s16,
    vsubq_s16,
};

use fearless_simd::{Neon, SimdBase, SimdFrom, u8x16, u16x8};

use super::{IntraSmoothMode, LANE_LEN, MAX_SMOOTH_SIDE, MULHRS_TABLES, smooth_tables};
use crate::{IntraRectBlockSize, ReconSample};

const DUP4_01: [u8; 16] = [0, 1, 0, 1, 0, 1, 0, 1, 2, 3, 2, 3, 2, 3, 2, 3];
const DUP4_23: [u8; 16] = [4, 5, 4, 5, 4, 5, 4, 5, 6, 7, 6, 7, 6, 7, 6, 7];

const MODE_SMOOTH: u8 = 0;
const MODE_VERTICAL: u8 = 1;
const MODE_HORIZONTAL: u8 = 2;

type Tables = [[&'static [u16; LANE_LEN]; 3]; 2];

#[derive(Clone, Copy)]
struct ColVecs {
    top: int16x8_t,
    diff_tb: int16x8_t,
    h_far: int16x8_t,
    h_blend: int16x8_t,
}

#[derive(Clone, Copy)]
struct CornerVecs {
    right: int16x8_t,
    bottom: int16x8_t,
}

#[derive(Clone, Copy)]
struct RowQuad {
    v_far: int16x4_t,
    v_blend: int16x4_t,
    d_lr: int16x4_t,
}

#[inline(always)]
fn split_row<T>(slice: &mut [T], stride: usize) -> (&mut [T], &mut [T]) {
    if slice.len() >= stride {
        slice.split_at_mut(stride)
    } else {
        (slice, &mut [])
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn load_above4<T: ReconSample>(token: Neon, src: &[T; 4]) -> int16x8_t {
    if let Some(b) = T::u8_slice(src).and_then(<[u8]>::first_chunk::<4>) {
        let rep = vreinterpret_u8_u32(vdup_n_u32(u32::from_ne_bytes(*b)));
        vreinterpretq_s16_u16(vmovl_u8(rep))
    } else if let Some(w) = T::u16_slice(src).and_then(<[u16]>::first_chunk::<4>) {
        let rep = [w[0], w[1], w[2], w[3], w[0], w[1], w[2], w[3]];
        vreinterpretq_s16_u16(u16x8::from_slice(token, &rep).into())
    } else {
        vdupq_n_s16(0)
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn load_above8<T: ReconSample>(token: Neon, src: &[T; 8]) -> int16x8_t {
    if let Some(b) = T::u8_slice(src) {
        let mut buf = [0u8; 16];
        buf[..8].copy_from_slice(b); // splot-copy-ok: pad 8-byte smooth edge load
        let v: uint8x16_t = u8x16::from_slice(token, &buf).into();
        vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(v)))
    } else if let Some(w) = T::u16_slice(src) {
        vreinterpretq_s16_u16(u16x8::from_slice(token, w).into())
    } else {
        vdupq_n_s16(0)
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn load_above16<T: ReconSample>(token: Neon, src: &[T; 16]) -> (int16x8_t, int16x8_t) {
    if let Some(b) = T::u8_slice(src) {
        let v: uint8x16_t = u8x16::from_slice(token, b).into();
        (
            vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(v))),
            vreinterpretq_s16_u16(vmovl_high_u8(v)),
        )
    } else if let Some(w) = T::u16_slice(src) {
        (
            vreinterpretq_s16_u16(u16x8::from_slice(token, &w[..8]).into()),
            vreinterpretq_s16_u16(u16x8::from_slice(token, &w[8..]).into()),
        )
    } else {
        (vdupq_n_s16(0), vdupq_n_s16(0))
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn store4_pair<T: ReconSample>(token: Neon, pair: int16x8_t, row0: &mut [T; 4], row1: &mut [T; 4]) {
    if let (Some(b0), Some(b1)) = (
        T::u8_slice_mut(row0).and_then(<[u8]>::first_chunk_mut::<4>),
        T::u8_slice_mut(row1).and_then(<[u8]>::first_chunk_mut::<4>),
    ) {
        let packed = vreinterpret_u32_u8(vmovn_u16(vreinterpretq_u16_s16(pair)));
        *b0 = vget_lane_u32::<0>(packed).to_ne_bytes();
        *b1 = vget_lane_u32::<1>(packed).to_ne_bytes();
    } else if let (Some(w0), Some(w1)) = (
        T::u16_slice_mut(row0).and_then(<[u16]>::first_chunk_mut::<4>),
        T::u16_slice_mut(row1).and_then(<[u16]>::first_chunk_mut::<4>),
    ) {
        let arr = u16x8::simd_from(token, vreinterpretq_u16_s16(pair)).to_array();
        *w0 = [arr[0], arr[1], arr[2], arr[3]];
        *w1 = [arr[4], arr[5], arr[6], arr[7]];
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn store8<T: ReconSample>(token: Neon, v: int16x8_t, out: &mut [T; 8]) {
    if let Some(b) = T::u8_slice_mut(out).and_then(<[u8]>::first_chunk_mut::<8>) {
        let packed = vreinterpret_u64_u8(vmovn_u16(vreinterpretq_u16_s16(v)));
        *b = vget_lane_u64::<0>(packed).to_ne_bytes();
    } else if let Some(w) = T::u16_slice_mut(out).and_then(<[u16]>::first_chunk_mut::<8>) {
        u16x8::simd_from(token, vreinterpretq_u16_s16(v)).store_array(w);
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn store16<T: ReconSample>(token: Neon, lo: int16x8_t, hi: int16x8_t, out: &mut [T; 16]) {
    if let Some(b) = T::u8_slice_mut(out).and_then(<[u8]>::first_chunk_mut::<16>) {
        let packed = vcombine_u8(
            vmovn_u16(vreinterpretq_u16_s16(lo)),
            vmovn_u16(vreinterpretq_u16_s16(hi)),
        );
        u8x16::simd_from(token, packed).store_array(b);
    } else if let Some(w) = T::u16_slice_mut(out) {
        u16x8::simd_from(token, vreinterpretq_u16_s16(lo)).store_slice(&mut w[..8]);
        u16x8::simd_from(token, vreinterpretq_u16_s16(hi)).store_slice(&mut w[8..]);
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn load_table8(token: Neon, table: &[u16; LANE_LEN], offset: usize) -> int16x8_t {
    vreinterpretq_s16_u16(u16x8::from_slice(token, &table[offset..offset + 8]).into())
}

#[inline]
#[target_feature(enable = "neon")]
fn load_table4(token: Neon, table: &[u16; LANE_LEN], offset: usize) -> int16x4_t {
    vget_low_s16(load_table8(token, table, offset))
}

#[inline]
#[target_feature(enable = "neon")]
fn eval_lane<const MODE: u8, const LANE: i32>(
    col: ColVecs,
    corners: CornerVecs,
    row: RowQuad,
    left_v: int16x8_t,
) -> int16x8_t {
    let vert = || {
        let pred = vaddq_s16(
            corners.bottom,
            vqrdmulhq_lane_s16::<LANE>(col.diff_tb, row.v_far),
        );
        vaddq_s16(
            pred,
            vqrdmulhq_lane_s16::<LANE>(vsubq_s16(col.top, pred), row.v_blend),
        )
    };
    let horiz = || {
        let pred = vaddq_s16(
            corners.right,
            vqrdmulhq_lane_s16::<LANE>(col.h_far, row.d_lr),
        );
        vaddq_s16(pred, vqrdmulhq_s16(vsubq_s16(left_v, pred), col.h_blend))
    };
    match MODE {
        MODE_VERTICAL => vert(),
        MODE_HORIZONTAL => horiz(),
        _ => vreinterpretq_s16_u16(vrhaddq_u16(
            vreinterpretq_u16_s16(vert()),
            vreinterpretq_u16_s16(horiz()),
        )),
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn eval_vec<const MODE: u8>(
    col: ColVecs,
    corners: CornerVecs,
    v_far: int16x8_t,
    v_blend: int16x8_t,
    left_v: int16x8_t,
) -> int16x8_t {
    let vert = || {
        let pred = vaddq_s16(corners.bottom, vqrdmulhq_s16(col.diff_tb, v_far));
        vaddq_s16(pred, vqrdmulhq_s16(vsubq_s16(col.top, pred), v_blend))
    };
    let horiz = || {
        let pred = vaddq_s16(
            corners.right,
            vqrdmulhq_s16(vsubq_s16(left_v, corners.right), col.h_far),
        );
        vaddq_s16(pred, vqrdmulhq_s16(vsubq_s16(left_v, pred), col.h_blend))
    };
    match MODE {
        MODE_VERTICAL => vert(),
        MODE_HORIZONTAL => horiz(),
        _ => vreinterpretq_s16_u16(vrhaddq_u16(
            vreinterpretq_u16_s16(vert()),
            vreinterpretq_u16_s16(horiz()),
        )),
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn corner_vecs<T: ReconSample>(corners: [T; 2]) -> CornerVecs {
    CornerVecs {
        right: vdupq_n_s16(corners[0].to_u16() as i16),
        bottom: vdupq_n_s16(corners[1].to_u16() as i16),
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn smooth_width16<T: ReconSample, const MODE: u8>(
    token: Neon,
    (width, height): (usize, usize),
    corners: [T; 2],
    [[h_far, _, h_blend], [v_far, _, v_blend]]: Tables,
    (left, above): (&[T; LANE_LEN], &[T]),
    (output, stride): (&mut [T], usize),
) {
    let cv = corner_vecs(corners);
    let right4 = vget_low_s16(cv.right);
    for chunk in (0..width).step_by(16) {
        let Some(ab) = above.get(chunk..).and_then(<[T]>::first_chunk::<16>) else {
            break;
        };
        let (top_lo, top_hi) = load_above16(token, ab);
        let col_lo = ColVecs {
            top: top_lo,
            diff_tb: vsubq_s16(top_lo, cv.bottom),
            h_far: load_table8(token, h_far, chunk),
            h_blend: load_table8(token, h_blend, chunk),
        };
        let col_hi = ColVecs {
            top: top_hi,
            diff_tb: vsubq_s16(top_hi, cv.bottom),
            h_far: load_table8(token, h_far, chunk + 8),
            h_blend: load_table8(token, h_blend, chunk + 8),
        };
        let mut rest = &mut *output;
        for row in (0..height).step_by(4) {
            let Some(l4) = left.get(row..).and_then(<[T]>::first_chunk::<4>) else {
                break;
            };
            let left4 = vget_low_s16(load_above4(token, l4));
            let rq = RowQuad {
                v_far: load_table4(token, v_far, row),
                v_blend: load_table4(token, v_blend, row),
                d_lr: vsub_s16(left4, right4),
            };
            macro_rules! emit {
                ($lane:literal) => {{
                    let lv = vdupq_lane_s16::<$lane>(left4);
                    let lo = eval_lane::<MODE, $lane>(col_lo, cv, rq, lv);
                    let hi = eval_lane::<MODE, $lane>(col_hi, cv, rq, lv);
                    let (out_row, next) = split_row(rest, stride);
                    rest = next;
                    if let Some(out) = out_row
                        .get_mut(chunk..)
                        .and_then(<[T]>::first_chunk_mut::<16>)
                    {
                        store16(token, lo, hi, out);
                    }
                }};
            }
            emit!(0);
            emit!(1);
            emit!(2);
            emit!(3);
        }
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn smooth_width8<T: ReconSample, const MODE: u8>(
    token: Neon,
    height: usize,
    corners: [T; 2],
    [[h_far, _, h_blend], [v_far, _, v_blend]]: Tables,
    (left, above): (&[T; LANE_LEN], &[T]),
    (output, stride): (&mut [T], usize),
) {
    let Some(ab) = above.first_chunk::<8>() else {
        return;
    };
    let cv = corner_vecs(corners);
    let right4 = vget_low_s16(cv.right);
    let top = load_above8(token, ab);
    let col = ColVecs {
        top,
        diff_tb: vsubq_s16(top, cv.bottom),
        h_far: load_table8(token, h_far, 0),
        h_blend: load_table8(token, h_blend, 0),
    };
    let mut rest = output;
    for row in (0..height).step_by(4) {
        let Some(l4) = left.get(row..).and_then(<[T]>::first_chunk::<4>) else {
            break;
        };
        let left4 = vget_low_s16(load_above4(token, l4));
        let rq = RowQuad {
            v_far: load_table4(token, v_far, row),
            v_blend: load_table4(token, v_blend, row),
            d_lr: vsub_s16(left4, right4),
        };
        macro_rules! emit {
            ($lane:literal) => {{
                let lv = vdupq_lane_s16::<$lane>(left4);
                let val = eval_lane::<MODE, $lane>(col, cv, rq, lv);
                let (out_row, next) = split_row(rest, stride);
                rest = next;
                if let Some(out) = out_row.first_chunk_mut::<8>() {
                    store8(token, val, out);
                }
            }};
        }
        emit!(0);
        emit!(1);
        emit!(2);
        emit!(3);
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn smooth_width4<T: ReconSample, const MODE: u8>(
    token: Neon,
    height: usize,
    corners: [T; 2],
    [[h_far, _, h_blend], [v_far, _, v_blend]]: Tables,
    (left, above): (&[T; LANE_LEN], &[T]),
    (output, stride): (&mut [T], usize),
) {
    let Some(ab) = above.first_chunk::<4>() else {
        return;
    };
    let cv = corner_vecs(corners);
    let top = load_above4(token, ab);
    let hf_half = load_table4(token, h_far, 0);
    let hb_half = load_table4(token, h_blend, 0);
    let col = ColVecs {
        top,
        diff_tb: vsubq_s16(top, cv.bottom),
        h_far: vcombine_s16(hf_half, hf_half),
        h_blend: vcombine_s16(hb_half, hb_half),
    };
    let idx01: uint8x16_t = u8x16::from_slice(token, &DUP4_01).into();
    let idx23: uint8x16_t = u8x16::from_slice(token, &DUP4_23).into();
    let mut rest = output;
    for row in (0..height).step_by(4) {
        let Some(l4) = left.get(row..).and_then(<[T]>::first_chunk::<4>) else {
            break;
        };
        let left_bytes = vreinterpretq_u8_s16(load_above4(token, l4));
        let vf_bytes = vreinterpretq_u8_s16(load_table8(token, v_far, row));
        let vb_bytes = vreinterpretq_u8_s16(load_table8(token, v_blend, row));
        macro_rules! emit_pair {
            ($idx:expr) => {{
                let val = eval_vec::<MODE>(
                    col,
                    cv,
                    vreinterpretq_s16_u8(vqtbl1q_u8(vf_bytes, $idx)),
                    vreinterpretq_s16_u8(vqtbl1q_u8(vb_bytes, $idx)),
                    vreinterpretq_s16_u8(vqtbl1q_u8(left_bytes, $idx)),
                );
                let (r0, tail) = split_row(rest, stride);
                let (r1, next) = split_row(tail, stride);
                rest = next;
                if let (Some(o0), Some(o1)) = (r0.first_chunk_mut::<4>(), r1.first_chunk_mut::<4>())
                {
                    store4_pair(token, val, o0, o1);
                }
            }};
        }
        emit_pair!(idx01);
        emit_pair!(idx23);
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn smooth_mode<T: ReconSample, const MODE: u8>(
    token: Neon,
    size: IntraRectBlockSize,
    corners: [T; 2],
    edges: (&[T; LANE_LEN], &[T]),
    out: (&mut [T], usize),
) {
    let width = size.width().min(MAX_SMOOTH_SIDE);
    let height = size.height().min(MAX_SMOOTH_SIDE);
    let tables = smooth_tables(size, &MULHRS_TABLES);
    match width {
        4 => smooth_width4::<T, MODE>(token, height, corners, tables, edges, out),
        8 => smooth_width8::<T, MODE>(token, height, corners, tables, edges, out),
        _ => smooth_width16::<T, MODE>(token, (width, height), corners, tables, edges, out),
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn smooth_dispatch<T: ReconSample>(
    token: Neon,
    size: IntraRectBlockSize,
    mode: IntraSmoothMode,
    corners: [T; 2],
    edges: (&[T; LANE_LEN], &[T]),
    out: (&mut [T], usize),
) {
    match mode {
        IntraSmoothMode::Smooth => smooth_mode::<T, MODE_SMOOTH>(token, size, corners, edges, out),
        IntraSmoothMode::SmoothVertical => {
            smooth_mode::<T, MODE_VERTICAL>(token, size, corners, edges, out);
        }
        IntraSmoothMode::SmoothHorizontal => {
            smooth_mode::<T, MODE_HORIZONTAL>(token, size, corners, edges, out);
        }
    }
}

fearless_simd::kernel!(
    #[inline]
    pub(super) fn predict_smooth_u8(
        token: Neon,
        size: IntraRectBlockSize,
        mode: IntraSmoothMode,
        corners: [u8; 2],
        left: &[u8; LANE_LEN],
        above: &[u8],
        output: &mut [u8],
        stride: usize,
    ) {
        smooth_dispatch(token, size, mode, corners, (left, above), (output, stride));
    }
);

fearless_simd::kernel!(
    #[inline]
    pub(super) fn predict_smooth_u16(
        token: Neon,
        size: IntraRectBlockSize,
        mode: IntraSmoothMode,
        corners: [u16; 2],
        left: &[u16; LANE_LEN],
        above: &[u16],
        output: &mut [u16],
        stride: usize,
    ) {
        smooth_dispatch(token, size, mode, corners, (left, above), (output, stride));
    }
);
