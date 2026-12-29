// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AArch64 NEON directional intra line filter and transpose kernels.

use core::arch::aarch64::{
    int16x4_t, int16x8_t, uint8x16_t, uint16x8_t, vcombine_u8, vcombine_u16, vdupq_n_u8,
    vdupq_n_u16, vget_low_s16, vget_low_u8, vgetq_lane_u64, vminq_u16, vmlal_high_lane_s16,
    vmlal_high_s16, vmlal_high_u8, vmlal_lane_s16, vmlal_s16, vmlal_u8, vmlsl_high_u8, vmlsl_u8,
    vmull_high_lane_s16, vmull_high_s16, vmull_high_u8, vmull_lane_s16, vmull_s16, vmull_u8,
    vqaddq_s16, vqrshrun_n_s16, vqrshrun_n_s32, vreinterpretq_s16_u16, vreinterpretq_u8_u32,
    vreinterpretq_u16_u8, vreinterpretq_u16_u32, vreinterpretq_u16_u64, vreinterpretq_u32_u16,
    vreinterpretq_u64_u8, vreinterpretq_u64_u16, vrshrn_n_u16, vtrn1q_u16, vtrn1q_u32, vtrn1q_u64,
    vtrn2q_u16, vtrn2q_u32, vtrn2q_u64, vzip1q_u8, vzip1q_u16, vzip1q_u32, vzip2q_u8, vzip2q_u16,
    vzip2q_u32,
};

use fearless_simd::{Neon, SimdBase, SimdFrom, i16x8, u8x16, u16x8};

use super::{LineFilter, PADDED_LEN, SmallLanes, TAPS, store_chunks, window_chunk};

#[inline]
#[target_feature(enable = "neon")]
fn idif_u8x16_win(token: Neon, w: &[u8; 19], [nt0, t1, t2, nt3]: [uint8x16_t; 4]) -> uint8x16_t {
    let x0: uint8x16_t = u8x16::from_slice(token, &w[0..16]).into();
    let x1: uint8x16_t = u8x16::from_slice(token, &w[1..17]).into();
    let x2: uint8x16_t = u8x16::from_slice(token, &w[2..18]).into();
    let x3: uint8x16_t = u8x16::from_slice(token, &w[3..19]).into();
    let p0_lo = vreinterpretq_s16_u16(vmlsl_u8(
        vmull_u8(vget_low_u8(x1), vget_low_u8(t1)),
        vget_low_u8(x0),
        vget_low_u8(nt0),
    ));
    let p1_lo = vreinterpretq_s16_u16(vmlsl_u8(
        vmull_u8(vget_low_u8(x2), vget_low_u8(t2)),
        vget_low_u8(x3),
        vget_low_u8(nt3),
    ));
    let sum_lo = vqaddq_s16(p0_lo, p1_lo);
    let p0_hi = vreinterpretq_s16_u16(vmlsl_high_u8(vmull_high_u8(x1, t1), x0, nt0));
    let p1_hi = vreinterpretq_s16_u16(vmlsl_high_u8(vmull_high_u8(x2, t2), x3, nt3));
    let sum_hi = vqaddq_s16(p0_hi, p1_hi);
    vcombine_u8(vqrshrun_n_s16::<7>(sum_lo), vqrshrun_n_s16::<7>(sum_hi))
}

#[inline]
#[target_feature(enable = "neon")]
fn bilinear_u8x16_win(token: Neon, w: &[u8; 17], [w1, w2]: [uint8x16_t; 2]) -> uint8x16_t {
    let x1: uint8x16_t = u8x16::from_slice(token, &w[0..16]).into();
    let x2: uint8x16_t = u8x16::from_slice(token, &w[1..17]).into();
    let lo = vmlal_u8(
        vmull_u8(vget_low_u8(x1), vget_low_u8(w1)),
        vget_low_u8(x2),
        vget_low_u8(w2),
    );
    let hi = vmlal_high_u8(vmull_high_u8(x1, w1), x2, w2);
    vcombine_u8(vrshrn_n_u16::<5>(lo), vrshrn_n_u16::<5>(hi))
}

#[inline]
#[target_feature(enable = "neon")]
fn idif_u8_taps(taps: [i8; 4]) -> [uint8x16_t; 4] {
    [
        vdupq_n_u8(taps[0].wrapping_neg() as u8),
        vdupq_n_u8(taps[1] as u8),
        vdupq_n_u8(taps[2] as u8),
        vdupq_n_u8(taps[3].wrapping_neg() as u8),
    ]
}

#[inline]
#[target_feature(enable = "neon")]
fn bilinear_u8_taps(taps: [i8; 4]) -> [uint8x16_t; 2] {
    [
        vdupq_n_u8((taps[1] as u8) >> 2),
        vdupq_n_u8((taps[2] as u8) >> 2),
    ]
}

#[inline]
#[target_feature(enable = "neon")]
fn filter_u8_line_inner(
    token: Neon,
    window: &[u8],
    filter: LineFilter,
    taps: [i8; 4],
    out: &mut [u8],
) {
    if filter == LineFilter::Bilinear {
        let w = bilinear_u8_taps(taps);
        store_chunks::<u8, 16>(out, |at| {
            let Some(win) = window.get(at + 1..).and_then(<[u8]>::first_chunk::<17>) else {
                return [0; 16];
            };
            u8x16::simd_from(token, bilinear_u8x16_win(token, win, w)).into()
        });
        return;
    }
    let tv = idif_u8_taps(taps);
    store_chunks::<u8, 16>(out, |at| {
        let Some(win) = window.get(at..).and_then(<[u8]>::first_chunk::<19>) else {
            return [0; 16];
        };
        u8x16::simd_from(token, idif_u8x16_win(token, win, tv)).into()
    });
}

fearless_simd::kernel!(
    #[inline]
    pub(super) fn filter_u8_neon(
        token: Neon,
        window: &[u8],
        filter: LineFilter,
        taps: [i8; 4],
        out: &mut [u8],
    ) {
        filter_u8_line_inner(token, window, filter, taps, out);
    }
);

#[inline]
#[target_feature(enable = "neon")]
fn idif_u16x8_win(token: Neon, w: &[u16; 11], vt: int16x4_t, vmax: uint16x8_t) -> uint16x8_t {
    let x0 = vreinterpretq_s16_u16(u16x8::from_slice(token, &w[0..8]).into());
    let x1 = vreinterpretq_s16_u16(u16x8::from_slice(token, &w[1..9]).into());
    let x2 = vreinterpretq_s16_u16(u16x8::from_slice(token, &w[2..10]).into());
    let x3 = vreinterpretq_s16_u16(u16x8::from_slice(token, &w[3..11]).into());
    let mut lo = vmull_lane_s16::<0>(vget_low_s16(x0), vt);
    lo = vmlal_lane_s16::<1>(lo, vget_low_s16(x1), vt);
    lo = vmlal_lane_s16::<2>(lo, vget_low_s16(x2), vt);
    lo = vmlal_lane_s16::<3>(lo, vget_low_s16(x3), vt);
    let mut hi = vmull_high_lane_s16::<0>(x0, vt);
    hi = vmlal_high_lane_s16::<1>(hi, x1, vt);
    hi = vmlal_high_lane_s16::<2>(hi, x2, vt);
    hi = vmlal_high_lane_s16::<3>(hi, x3, vt);
    vminq_u16(
        vcombine_u16(vqrshrun_n_s32::<7>(lo), vqrshrun_n_s32::<7>(hi)),
        vmax,
    )
}

#[inline]
#[target_feature(enable = "neon")]
fn load_taps_s16x4(token: Neon, taps: [i8; 4]) -> int16x4_t {
    let arr = [
        i16::from(taps[0]),
        i16::from(taps[1]),
        i16::from(taps[2]),
        i16::from(taps[3]),
        0,
        0,
        0,
        0,
    ];
    let v: int16x8_t = i16x8::load_array_ref(token, &arr).into();
    vget_low_s16(v)
}

fearless_simd::kernel!(
    #[inline]
    pub(super) fn line_lanes_u16_neon(
        token: Neon,
        window: &[u16],
        taps: [i8; 4],
        max: u16,
        out: &mut [u16],
    ) {
        let vt = load_taps_s16x4(token, taps);
        let vmax = vdupq_n_u16(max);
        if out.len() >= 16 {
            store_chunks::<u16, 16>(out, |at| {
                let Some(win) = window.get(at..).and_then(<[u16]>::first_chunk::<19>) else {
                    return [0; 16];
                };
                let (Some(w0), Some(w1)) = (win.first_chunk::<11>(), win.last_chunk::<11>()) else {
                    return [0; 16];
                };
                let mut dst = [0u16; 16];
                u16x8::simd_from(token, idif_u16x8_win(token, w0, vt, vmax))
                    .store_slice(&mut dst[..8]);
                u16x8::simd_from(token, idif_u16x8_win(token, w1, vt, vmax))
                    .store_slice(&mut dst[8..]);
                dst
            });
            return;
        }
        store_chunks::<u16, 8>(out, |at| {
            let Some(win) = window.get(at..).and_then(<[u16]>::first_chunk::<11>) else {
                return [0; 8];
            };
            u16x8::simd_from(token, idif_u16x8_win(token, win, vt, vmax)).into()
        });
    }
);

fearless_simd::kernel!(
    #[inline]
    pub(super) fn small_lanes_u16_idif_neon(
        token: Neon,
        lanes: &SmallLanes<u16>,
        max: u16,
    ) -> [u16; 16] {
        let vmax = vdupq_n_u16(max);
        let half = |off: usize| -> [u16; 8] {
            let s16 = |src: &[u16; 32]| {
                vreinterpretq_s16_u16(u16x8::from_slice(token, &src[off..off + 8]).into())
            };
            let (x0, x1, x2, x3) = (
                s16(&lanes.taps[0]),
                s16(&lanes.taps[1]),
                s16(&lanes.taps[2]),
                s16(&lanes.taps[3]),
            );
            let (w0, w1, w2, w3) = (
                s16(&lanes.weights[0]),
                s16(&lanes.weights[1]),
                s16(&lanes.weights[2]),
                s16(&lanes.weights[3]),
            );
            let mut lo = vmull_s16(vget_low_s16(x0), vget_low_s16(w0));
            lo = vmlal_s16(lo, vget_low_s16(x1), vget_low_s16(w1));
            lo = vmlal_s16(lo, vget_low_s16(x2), vget_low_s16(w2));
            lo = vmlal_s16(lo, vget_low_s16(x3), vget_low_s16(w3));
            let mut hi = vmull_high_s16(x0, w0);
            hi = vmlal_high_s16(hi, x1, w1);
            hi = vmlal_high_s16(hi, x2, w2);
            hi = vmlal_high_s16(hi, x3, w3);
            let res = vminq_u16(
                vcombine_u16(vqrshrun_n_s32::<7>(lo), vqrshrun_n_s32::<7>(hi)),
                vmax,
            );
            u16x8::simd_from(token, res).into()
        };
        let mut out = [0u16; 16];
        out[..8].copy_from_slice(&half(0)); // splot-copy-ok: combine two 8-lane NEON halves
        out[8..].copy_from_slice(&half(8)); // splot-copy-ok: combine two 8-lane NEON halves
        out
    }
);

fearless_simd::kernel!(
    #[inline]
    pub(super) fn block_lines_u8_neon(
        token: Neon,
        edge_samples: &[u8; PADDED_LEN],
        edge_end: usize,
        request: (LineFilter, usize, usize),
        len: usize,
        count: usize,
        out: &mut [u8],
        stride: usize,
    ) {
        let (filter, step, mrl) = request;
        let lead = usize::from(filter == LineFilter::Idif);
        let fidx = filter as usize;
        let mut idx = mrl * step;
        for row in out.chunks_mut(stride).take(count) {
            idx += step;
            let first = ((idx >> 6) + lead).min(edge_end);
            let shift = (idx >> 1) & 31;
            let Some(dst) = row.get_mut(..len) else {
                break;
            };
            if shift == 0 {
                store_chunks::<u8, 16>(dst, |at| window_chunk(&edge_samples[first + 1..], at));
            } else {
                filter_u8_line_inner(
                    token,
                    &edge_samples[first..],
                    filter,
                    TAPS[fidx][shift],
                    dst,
                );
            }
        }
    }
);

fearless_simd::kernel!(
    #[inline]
    pub(super) fn transpose_tiles_u8_neon(
        token: Neon,
        width: usize,
        height: usize,
        columns: &[u8],
        output: &mut [u8],
        stride: usize,
    ) {
        let mut c0 = 0;
        while c0 + 8 <= width {
            let mut r0 = 0;
            while r0 + 16 <= height {
                let col = |c: usize| -> uint8x16_t {
                    u8x16::load_array(token, window_chunk(columns, (c0 + c) * height + r0)).into()
                };
                let p0 = vreinterpretq_u16_u8(vzip1q_u8(col(0), col(1)));
                let p1 = vreinterpretq_u16_u8(vzip1q_u8(col(2), col(3)));
                let p2 = vreinterpretq_u16_u8(vzip1q_u8(col(4), col(5)));
                let p3 = vreinterpretq_u16_u8(vzip1q_u8(col(6), col(7)));
                let q0 = vreinterpretq_u16_u8(vzip2q_u8(col(0), col(1)));
                let q1 = vreinterpretq_u16_u8(vzip2q_u8(col(2), col(3)));
                let q2 = vreinterpretq_u16_u8(vzip2q_u8(col(4), col(5)));
                let q3 = vreinterpretq_u16_u8(vzip2q_u8(col(6), col(7)));
                let mut emit8 = |base_r: usize, a0, a1, a2, a3| {
                    let l0 = vreinterpretq_u32_u16(vzip1q_u16(a0, a1));
                    let h0 = vreinterpretq_u32_u16(vzip2q_u16(a0, a1));
                    let l1 = vreinterpretq_u32_u16(vzip1q_u16(a2, a3));
                    let h1 = vreinterpretq_u32_u16(vzip2q_u16(a2, a3));
                    let pairs = [
                        vreinterpretq_u64_u8(vreinterpretq_u8_u32(vzip1q_u32(l0, l1))),
                        vreinterpretq_u64_u8(vreinterpretq_u8_u32(vzip2q_u32(l0, l1))),
                        vreinterpretq_u64_u8(vreinterpretq_u8_u32(vzip1q_u32(h0, h1))),
                        vreinterpretq_u64_u8(vreinterpretq_u8_u32(vzip2q_u32(h0, h1))),
                    ];
                    for (k, pair) in pairs.into_iter().enumerate() {
                        if let Some(d) = output
                            .get_mut((base_r + 2 * k) * stride + c0..)
                            .and_then(<[u8]>::first_chunk_mut::<8>)
                        {
                            *d = vgetq_lane_u64::<0>(pair).to_ne_bytes();
                        }
                        if let Some(d) = output
                            .get_mut((base_r + 2 * k + 1) * stride + c0..)
                            .and_then(<[u8]>::first_chunk_mut::<8>)
                        {
                            *d = vgetq_lane_u64::<1>(pair).to_ne_bytes();
                        }
                    }
                };
                emit8(r0, p0, p1, p2, p3);
                emit8(r0 + 8, q0, q1, q2, q3);
                r0 += 16;
            }
            c0 += 8;
        }
    }
);

fearless_simd::kernel!(
    #[inline]
    pub(super) fn transpose_tiles_u16_neon(
        token: Neon,
        width: usize,
        height: usize,
        columns: &[u16],
        output: &mut [u16],
        stride: usize,
    ) {
        let mut c0 = 0;
        while c0 + 8 <= width {
            let mut r0 = 0;
            while r0 + 8 <= height {
                let col = |c: usize| -> uint16x8_t {
                    u16x8::load_array(token, window_chunk(columns, (c0 + c) * height + r0)).into()
                };
                let (c_0, c_1, c_2, c_3, c_4, c_5, c_6, c_7) = (
                    col(0),
                    col(1),
                    col(2),
                    col(3),
                    col(4),
                    col(5),
                    col(6),
                    col(7),
                );
                let a0 = vreinterpretq_u32_u16(vtrn1q_u16(c_0, c_1));
                let a1 = vreinterpretq_u32_u16(vtrn2q_u16(c_0, c_1));
                let a2 = vreinterpretq_u32_u16(vtrn1q_u16(c_2, c_3));
                let a3 = vreinterpretq_u32_u16(vtrn2q_u16(c_2, c_3));
                let a4 = vreinterpretq_u32_u16(vtrn1q_u16(c_4, c_5));
                let a5 = vreinterpretq_u32_u16(vtrn2q_u16(c_4, c_5));
                let a6 = vreinterpretq_u32_u16(vtrn1q_u16(c_6, c_7));
                let a7 = vreinterpretq_u32_u16(vtrn2q_u16(c_6, c_7));
                let b0 = vreinterpretq_u64_u16(vreinterpretq_u16_u32(vtrn1q_u32(a0, a2)));
                let b1 = vreinterpretq_u64_u16(vreinterpretq_u16_u32(vtrn1q_u32(a1, a3)));
                let b2 = vreinterpretq_u64_u16(vreinterpretq_u16_u32(vtrn2q_u32(a0, a2)));
                let b3 = vreinterpretq_u64_u16(vreinterpretq_u16_u32(vtrn2q_u32(a1, a3)));
                let b4 = vreinterpretq_u64_u16(vreinterpretq_u16_u32(vtrn1q_u32(a4, a6)));
                let b5 = vreinterpretq_u64_u16(vreinterpretq_u16_u32(vtrn1q_u32(a5, a7)));
                let b6 = vreinterpretq_u64_u16(vreinterpretq_u16_u32(vtrn2q_u32(a4, a6)));
                let b7 = vreinterpretq_u64_u16(vreinterpretq_u16_u32(vtrn2q_u32(a5, a7)));
                let rows = [
                    vreinterpretq_u16_u64(vtrn1q_u64(b0, b4)),
                    vreinterpretq_u16_u64(vtrn1q_u64(b1, b5)),
                    vreinterpretq_u16_u64(vtrn1q_u64(b2, b6)),
                    vreinterpretq_u16_u64(vtrn1q_u64(b3, b7)),
                    vreinterpretq_u16_u64(vtrn2q_u64(b0, b4)),
                    vreinterpretq_u16_u64(vtrn2q_u64(b1, b5)),
                    vreinterpretq_u16_u64(vtrn2q_u64(b2, b6)),
                    vreinterpretq_u16_u64(vtrn2q_u64(b3, b7)),
                ];
                for (row, vec) in rows.into_iter().enumerate() {
                    if let Some(dst) = output
                        .get_mut((r0 + row) * stride + c0..)
                        .and_then(<[u16]>::first_chunk_mut::<8>)
                    {
                        u16x8::simd_from(token, vec).store_array(dst);
                    }
                }
                r0 += 8;
            }
            c0 += 8;
        }
    }
);
