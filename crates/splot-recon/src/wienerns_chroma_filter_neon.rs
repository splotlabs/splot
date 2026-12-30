// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AArch64 NEON luma downsampling and chroma Wiener NS filter kernels.

#![expect(clippy::inline_always, reason = "hot NEON chroma filter helpers")]

use core::arch::aarch64::*;
use fearless_simd::{Neon, Simd, SimdBase, SimdFrom, i16x8, u8x16, u16x8};

use super::{
    LumaSimdSource, MODE_BLEND_BOX, MODE_BLEND_VERTICAL, MODE_PICK_EVEN,
    WIENER_NS_CHROMA_COEFF_SLOTS, WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS,
    WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_UV_PAIRS,
};

#[inline(always)]
pub(super) fn downsample_group<S: Simd, T: LumaSimdSource + crate::ReconSample, const MODE: u8>(
    simd: S,
    top0: &[T; 16],
    top1: &[T; 16],
    bot0: &[T; 16],
    bot1: &[T; 16],
) -> Option<fearless_simd::u16x16<S>> {
    let fearless_simd::Level::Neon(t) = simd.level() else {
        return None;
    };
    let chunk = |r| T::u8_slice(r).and_then(<[u8]>::first_chunk::<16>);
    let [lo, hi] = downsample_u8::<MODE>(t, chunk(top0)?, chunk(top1)?, chunk(bot0)?, chunk(bot1)?);
    let [lo, hi] = [u16x8::simd_from(t, lo), u16x8::simd_from(t, hi)]
        .map(|v| u16x8::load_array(simd, v.into()));
    Some(simd.combine_u16x8(lo, hi))
}

fearless_simd::kernel!(
    #[inline(always)]
    fn downsample_u8<const MODE: u8>(
        t: Neon,
        top0: &[u8; 16],
        top1: &[u8; 16],
        bot0: &[u8; 16],
        bot1: &[u8; 16],
    ) -> [uint16x8_t; 2] {
        let t0: uint8x16_t = u8x16::load_array_ref(t, top0).into();
        let t1: uint8x16_t = u8x16::load_array_ref(t, top1).into();
        if MODE == MODE_PICK_EVEN {
            let even = vuzp1q_u8(t0, t1);
            return [vmovl_u8(vget_low_u8(even)), vmovl_high_u8(even)];
        }
        let b0: uint8x16_t = u8x16::load_array_ref(t, bot0).into();
        let b1: uint8x16_t = u8x16::load_array_ref(t, bot1).into();
        if MODE == MODE_BLEND_VERTICAL {
            let te = vuzp1q_u8(t0, t1);
            let be = vuzp1q_u8(b0, b1);
            return [
                vshrq_n_u16::<1>(vaddl_u8(vget_low_u8(te), vget_low_u8(be))),
                vshrq_n_u16::<1>(vaddl_high_u8(te, be)),
            ];
        }
        let _ = MODE_BLEND_BOX;
        [
            vshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(t0), b0)),
            vshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(t1), b1)),
        ]
    }
);

const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
const ROWS1: usize = 2 * R + 1;
const ROWS2: usize = ROWS1 + 1;
const REACH16: usize = 16 + 2 * R;
const REACH8: usize = 8 + 2 * R;

type Plane<'a> = &'a [&'a [u16]];

fearless_simd::kernel!(
    #[inline]
    pub(super) fn filter_block(
        t: Neon,
        output: (&mut [u16], usize),
        size: (usize, usize),
        chroma: Plane<'_>,
        luma: Plane<'_>,
        coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
        max_sample: u16,
    ) -> bool {
        dispatch_rows::<u16>(t, output, size, chroma, luma, coeffs, max_sample)
    }
);

fearless_simd::kernel!(
    #[inline]
    pub(super) fn filter_block_bytes(
        t: Neon,
        output: (&mut [u8], usize),
        size: (usize, usize),
        chroma: &[&[u8]],
        luma: Plane<'_>,
        coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
        max_sample: u16,
    ) -> bool {
        dispatch_rows::<u8>(t, output, size, chroma, luma, coeffs, max_sample)
    }
);

#[inline(always)]
fn window5<'a, S>(plane: &[&'a [S]], r: usize, reach: usize) -> Option<[&'a [S]; ROWS1]> {
    let [r0, r1, r2, r3, r4] = *plane.get(r..)?.first_chunk::<ROWS1>()?;
    Some([
        r0.get(..reach)?,
        r1.get(..reach)?,
        r2.get(..reach)?,
        r3.get(..reach)?,
        r4.get(..reach)?,
    ])
}

#[inline(always)]
fn window6<'a, S>(plane: &[&'a [S]], r: usize, reach: usize) -> Option<[&'a [S]; ROWS2]> {
    let [r0, r1, r2, r3, r4] = window5(plane, r, reach)?;
    Some([r0, r1, r2, r3, r4, plane.get(r + 5)?.get(..reach)?])
}

#[inline(always)]
fn group5<'a, S, const REACH: usize>(
    rows: &[&'a [S]; ROWS1],
    c: usize,
) -> Option<[&'a [S; REACH]; ROWS1]> {
    let chunk = |k: usize| rows[k].get(c..)?.first_chunk::<REACH>();
    Some([chunk(0)?, chunk(1)?, chunk(2)?, chunk(3)?, chunk(4)?])
}

#[inline(always)]
fn group6<'a, S, const REACH: usize>(
    rows: &[&'a [S]; ROWS2],
    c: usize,
) -> Option<[&'a [S; REACH]; ROWS2]> {
    let [r0, r1, r2, r3, r4] = group5::<S, REACH>(rows.first_chunk()?, c)?;
    Some([
        r0,
        r1,
        r2,
        r3,
        r4,
        rows[5].get(c..)?.first_chunk::<REACH>()?,
    ])
}

#[inline]
#[target_feature(enable = "neon")]
fn load_u16_8<const N: usize, const REACH: usize>(
    t: Neon,
    grp: &[&[u16; REACH]; N],
    row: usize,
    col: usize,
) -> int16x8_t {
    match grp
        .get(row)
        .and_then(|r| r.get(col..))
        .and_then(<[u16]>::first_chunk::<8>)
    {
        Some(lanes) => vreinterpretq_s16_u16(u16x8::load_array_ref(t, lanes).into()),
        None => vdupq_n_s16(0),
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn load_u16_16<const N: usize>(
    t: Neon,
    grp: &[&[u16; REACH16]; N],
    row: usize,
    col: usize,
) -> [int16x8_t; 2] {
    [
        load_u16_8(t, grp, row, col),
        load_u16_8(t, grp, row, col + 8),
    ]
}

trait NeonChromaSample: Copy {
    const IS_BYTE: bool;
    type Raw16: Copy;
    type Raw8: Copy;

    fn load16<const N: usize>(
        t: Neon,
        grp: &[&[Self; REACH16]; N],
        row: usize,
        col: usize,
    ) -> Self::Raw16;
    fn widen16(t: Neon, raw: Self::Raw16) -> [int16x8_t; 2];
    fn add_pair16(t: Neon, a: Self::Raw16, b: Self::Raw16) -> [int16x8_t; 2];
    fn store16(t: Neon, target: &mut [Self], c: usize, low: uint16x8_t, high: uint16x8_t) -> bool;

    fn load8<const N: usize>(
        t: Neon,
        grp: &[&[Self; REACH8]; N],
        row: usize,
        col: usize,
    ) -> Self::Raw8;
    fn widen8(t: Neon, raw: Self::Raw8) -> int16x8_t;
    fn add_pair8(t: Neon, a: Self::Raw8, b: Self::Raw8) -> int16x8_t;
    fn store8(t: Neon, target: &mut [Self], c: usize, vals: uint16x8_t) -> bool;
}

impl NeonChromaSample for u8 {
    const IS_BYTE: bool = true;
    type Raw16 = uint8x16_t;
    type Raw8 = uint8x8_t;

    #[inline(always)]
    fn load16<const N: usize>(
        t: Neon,
        grp: &[&[u8; REACH16]; N],
        row: usize,
        col: usize,
    ) -> uint8x16_t {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel<const N: usize>(
                t: Neon,
                grp: &[&[u8; REACH16]; N],
                row: usize,
                col: usize,
            ) -> uint8x16_t {
                match grp
                    .get(row)
                    .and_then(|r| r.get(col..))
                    .and_then(<[u8]>::first_chunk::<16>)
                {
                    Some(lanes) => u8x16::load_array_ref(t, lanes).into(),
                    None => vdupq_n_u8(0),
                }
            }
        );
        kernel(t, grp, row, col)
    }

    #[inline(always)]
    fn widen16(t: Neon, raw: uint8x16_t) -> [int16x8_t; 2] {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(_t: Neon, raw: uint8x16_t) -> [int16x8_t; 2] {
                [
                    vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(raw))),
                    vreinterpretq_s16_u16(vmovl_high_u8(raw)),
                ]
            }
        );
        kernel(t, raw)
    }

    #[inline(always)]
    fn add_pair16(t: Neon, a: uint8x16_t, b: uint8x16_t) -> [int16x8_t; 2] {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(_t: Neon, a: uint8x16_t, b: uint8x16_t) -> [int16x8_t; 2] {
                [
                    vreinterpretq_s16_u16(vaddl_u8(vget_low_u8(a), vget_low_u8(b))),
                    vreinterpretq_s16_u16(vaddl_high_u8(a, b)),
                ]
            }
        );
        kernel(t, a, b)
    }

    #[inline(always)]
    fn store16(t: Neon, target: &mut [u8], c: usize, low: uint16x8_t, high: uint16x8_t) -> bool {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(
                t: Neon,
                target: &mut [u8],
                c: usize,
                low: uint16x8_t,
                high: uint16x8_t,
            ) -> bool {
                let Some(slot) = target.get_mut(c..).and_then(<[u8]>::first_chunk_mut::<16>) else {
                    return false;
                };
                u8x16::<Neon>::simd_from(t, vmovn_high_u16(vmovn_u16(low), high)).store_array(slot);
                true
            }
        );
        kernel(t, target, c, low, high)
    }

    #[inline(always)]
    fn load8<const N: usize>(
        t: Neon,
        grp: &[&[u8; REACH8]; N],
        row: usize,
        col: usize,
    ) -> uint8x8_t {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel<const N: usize>(
                _t: Neon,
                grp: &[&[u8; REACH8]; N],
                row: usize,
                col: usize,
            ) -> uint8x8_t {
                match grp
                    .get(row)
                    .and_then(|r| r.get(col..))
                    .and_then(<[u8]>::first_chunk::<8>)
                {
                    Some(lanes) => vcreate_u8(u64::from_le_bytes(*lanes)),
                    None => vdup_n_u8(0),
                }
            }
        );
        kernel(t, grp, row, col)
    }

    #[inline(always)]
    fn widen8(t: Neon, raw: uint8x8_t) -> int16x8_t {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(_t: Neon, raw: uint8x8_t) -> int16x8_t {
                vreinterpretq_s16_u16(vmovl_u8(raw))
            }
        );
        kernel(t, raw)
    }

    #[inline(always)]
    fn add_pair8(t: Neon, a: uint8x8_t, b: uint8x8_t) -> int16x8_t {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(_t: Neon, a: uint8x8_t, b: uint8x8_t) -> int16x8_t {
                vreinterpretq_s16_u16(vaddl_u8(a, b))
            }
        );
        kernel(t, a, b)
    }

    #[inline(always)]
    fn store8(t: Neon, target: &mut [u8], c: usize, vals: uint16x8_t) -> bool {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(_t: Neon, target: &mut [u8], c: usize, vals: uint16x8_t) -> bool {
                let Some(slot) = target.get_mut(c..).and_then(<[u8]>::first_chunk_mut::<8>) else {
                    return false;
                };
                *slot = vget_lane_u64::<0>(vreinterpret_u64_u8(vmovn_u16(vals))).to_le_bytes();
                true
            }
        );
        kernel(t, target, c, vals)
    }
}

impl NeonChromaSample for u16 {
    const IS_BYTE: bool = false;
    type Raw16 = [int16x8_t; 2];
    type Raw8 = int16x8_t;

    #[inline(always)]
    fn load16<const N: usize>(
        t: Neon,
        grp: &[&[u16; REACH16]; N],
        row: usize,
        col: usize,
    ) -> [int16x8_t; 2] {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel<const N: usize>(
                t: Neon,
                grp: &[&[u16; REACH16]; N],
                row: usize,
                col: usize,
            ) -> [int16x8_t; 2] {
                load_u16_16(t, grp, row, col)
            }
        );
        kernel(t, grp, row, col)
    }

    #[inline(always)]
    fn widen16(_t: Neon, raw: [int16x8_t; 2]) -> [int16x8_t; 2] {
        raw
    }

    #[inline(always)]
    fn add_pair16(t: Neon, a: [int16x8_t; 2], b: [int16x8_t; 2]) -> [int16x8_t; 2] {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(_t: Neon, a: [int16x8_t; 2], b: [int16x8_t; 2]) -> [int16x8_t; 2] {
                [vaddq_s16(a[0], b[0]), vaddq_s16(a[1], b[1])]
            }
        );
        kernel(t, a, b)
    }

    #[inline(always)]
    fn store16(t: Neon, target: &mut [u16], c: usize, low: uint16x8_t, high: uint16x8_t) -> bool {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(
                t: Neon,
                target: &mut [u16],
                c: usize,
                low: uint16x8_t,
                high: uint16x8_t,
            ) -> bool {
                let Some(slot) = target.get_mut(c..).and_then(<[u16]>::first_chunk_mut::<16>)
                else {
                    return false;
                };
                let (dst_lo, dst_hi) = slot.split_at_mut(8);
                u16x8::<Neon>::simd_from(t, low).store_slice(dst_lo);
                u16x8::<Neon>::simd_from(t, high).store_slice(dst_hi);
                true
            }
        );
        kernel(t, target, c, low, high)
    }

    #[inline(always)]
    fn load8<const N: usize>(
        t: Neon,
        grp: &[&[u16; REACH8]; N],
        row: usize,
        col: usize,
    ) -> int16x8_t {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel<const N: usize>(
                t: Neon,
                grp: &[&[u16; REACH8]; N],
                row: usize,
                col: usize,
            ) -> int16x8_t {
                load_u16_8(t, grp, row, col)
            }
        );
        kernel(t, grp, row, col)
    }

    #[inline(always)]
    fn widen8(_t: Neon, raw: int16x8_t) -> int16x8_t {
        raw
    }

    #[inline(always)]
    fn add_pair8(t: Neon, a: int16x8_t, b: int16x8_t) -> int16x8_t {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(_t: Neon, a: int16x8_t, b: int16x8_t) -> int16x8_t {
                vaddq_s16(a, b)
            }
        );
        kernel(t, a, b)
    }

    #[inline(always)]
    fn store8(t: Neon, target: &mut [u16], c: usize, vals: uint16x8_t) -> bool {
        fearless_simd::kernel!(
            #[inline(always)]
            fn kernel(t: Neon, target: &mut [u16], c: usize, vals: uint16x8_t) -> bool {
                let Some(slot) = target.get_mut(c..).and_then(<[u16]>::first_chunk_mut::<8>) else {
                    return false;
                };
                u16x8::<Neon>::simd_from(t, vals).store_array(slot);
                true
            }
        );
        kernel(t, target, c, vals)
    }
}

/// Checks whether even/odd tap groups fit in two `i16` sums without intermediate overflow.
fn fits_narrow(coeffs: &[i16; WIENER_NS_CHROMA_COEFFS], luma_taps: usize, max_sample: u16) -> bool {
    if max_sample > u16::from(u8::MAX) {
        return false;
    }
    let max_s = i32::from(max_sample);
    let (mut pos, mut neg) = ([0i32; 2], [0i32; 2]);
    for (j, &w) in coeffs[..WIENER_NS_CHROMA_COEFF_SLOTS].iter().enumerate() {
        let v = i32::from(w) * (2 * max_s);
        pos[j & 1] += v.max(0);
        neg[j & 1] += (-v).max(0);
    }
    for (i, &w) in coeffs[WIENER_NS_CHROMA_COEFF_SLOTS..WIENER_NS_CHROMA_COEFF_SLOTS + luma_taps]
        .iter()
        .enumerate()
    {
        let v = i32::from(w) * max_s;
        pos[i & 1] += v.max(0);
        neg[i & 1] += (-v).max(0);
    }
    let limit = i32::from(i16::MAX);
    pos[0] <= limit && neg[0] <= limit && pos[1] <= limit && neg[1] <= limit
}

#[inline]
#[target_feature(enable = "neon")]
fn pack_weights(
    t: Neon,
    coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
) -> Option<([int16x8_t; 3], usize)> {
    let (uv, y) = coeffs.split_at(WIENER_NS_CHROMA_COEFF_SLOTS);
    let sum = |taps: &[i16]| taps.iter().copied().map(i32::from).sum::<i32>();
    let uv_center = i16::try_from(128 - 2 * sum(uv)).ok()?;
    let y_center = i16::try_from(-sum(y)).ok()?;
    let mut lanes = [[0; 8]; 3];
    lanes.as_flattened_mut()[..WIENER_NS_CHROMA_COEFFS].copy_from_slice(coeffs); // splot-copy-ok: pack three weight vectors
    lanes[2][2] = uv_center;
    lanes[2][3] = y_center;
    let luma_taps = if y[4..] != [0; 8] {
        12
    } else if y[..4] != [0; 4] {
        4
    } else {
        0
    };
    Some((lanes.map(|v| i16x8::load_array(t, v).into()), luma_taps))
}

#[inline]
#[target_feature(enable = "neon")]
fn dispatch_rows<S: NeonChromaSample>(
    t: Neon,
    output: (&mut [S], usize),
    size: (usize, usize),
    chroma: &[&[S]],
    luma: Plane<'_>,
    coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
    max_sample: u16,
) -> bool {
    let (width, height) = size;
    if width < 8 || height == 0 {
        return false;
    }
    let Some((weights, luma_taps)) = pack_weights(t, coeffs) else {
        return false;
    };
    let narrow = S::IS_BYTE && fits_narrow(coeffs, luma_taps, max_sample);
    if width >= 16 {
        if S::IS_BYTE && height >= 2 && narrow {
            return match luma_taps {
                0 => {
                    filter_pairs16::<S, 0, true>(t, output, size, chroma, luma, weights, max_sample)
                }
                4 => {
                    filter_pairs16::<S, 4, true>(t, output, size, chroma, luma, weights, max_sample)
                }
                _ => filter_pairs16::<S, 12, true>(
                    t, output, size, chroma, luma, weights, max_sample,
                ),
            };
        }
        return match luma_taps {
            0 => filter_single16::<S, 0>(t, output, size, chroma, luma, weights, max_sample),
            4 => filter_single16::<S, 4>(t, output, size, chroma, luma, weights, max_sample),
            _ => filter_single16::<S, 12>(t, output, size, chroma, luma, weights, max_sample),
        };
    }
    if height < 2 {
        return false;
    }
    if S::IS_BYTE && narrow {
        match luma_taps {
            0 => filter_pairs8::<S, 0, true>(t, output, size, chroma, luma, weights, max_sample),
            4 => filter_pairs8::<S, 4, true>(t, output, size, chroma, luma, weights, max_sample),
            _ => filter_pairs8::<S, 12, true>(t, output, size, chroma, luma, weights, max_sample),
        }
    } else {
        match luma_taps {
            0 => filter_pairs8::<S, 0, false>(t, output, size, chroma, luma, weights, max_sample),
            4 => filter_pairs8::<S, 4, false>(t, output, size, chroma, luma, weights, max_sample),
            _ => filter_pairs8::<S, 12, false>(t, output, size, chroma, luma, weights, max_sample),
        }
    }
}

/// Fused 2-row schedule reusing the 8 shared `(row, col)` taps across rows `r` and `r + 1`.
/// In `NARROW` mode, defers `i32` center accumulators until after all `i16` taps finish.
macro_rules! define_filter_pairs {
    (
        $fn_name:ident,
        $step:literal,
        $reach:ident,
        $load_chroma:ident,
        $widen_chroma:ident,
        $add_pair:ident,
        $load_luma:ident,
        $acc_zero:ident,
        $acc_init:ident,
        $acc_mac_center:ident,
        $acc_mac_i32:ident,
        $grp_zero:ident,
        $grp_mul:ident,
        $grp_mla:ident,
        $fold_narrow:ident,
        $finish_store:ident
    ) => {
        #[inline]
        #[target_feature(enable = "neon")]
        fn $fn_name<S: NeonChromaSample, const LUMA_TAPS: usize, const NARROW: bool>(
            t: Neon,
            (output, output_stride): (&mut [S], usize),
            (width, height): (usize, usize),
            chroma: &[&[S]],
            luma: Plane<'_>,
            weights: [int16x8_t; 3],
            max_sample: u16,
        ) -> bool {
            let row_reach = width + 2 * R;
            let max = vdupq_n_u16(max_sample);
            for y in (0..height).step_by(2) {
                let r = y.min(height - 2);
                let start = r * output_stride;
                let Some(pair_out) = output.get_mut(start..start + output_stride + width) else {
                    return false;
                };
                let (out0, out1) = pair_out.split_at_mut(output_stride);
                let (out0, out1) = (&mut out0[..width], &mut out1[..width]);
                let Some(chroma_rows) = window6::<S>(chroma, r, row_reach) else {
                    return false;
                };
                let luma_rows = if LUMA_TAPS > 0 {
                    match window6::<u16>(luma, r, row_reach) {
                        Some(rows) => Some(rows),
                        None => return false,
                    }
                } else {
                    None
                };
                let mut c = 0;
                while c < width {
                    c = c.min(width - $step);
                    let Some(cg) = group6::<S, $reach>(&chroma_rows, c) else {
                        return false;
                    };
                    let lc = |row: usize, col: usize| S::$load_chroma(t, &cg, row, col);
                    let (c22, c32) = (lc(2, 2), lc(3, 2));
                    let mut acc0 = if NARROW {
                        $acc_zero()
                    } else {
                        $acc_init(S::$widen_chroma(t, c22), weights[2])
                    };
                    let mut acc1 = if NARROW {
                        $acc_zero()
                    } else {
                        $acc_init(S::$widen_chroma(t, c32), weights[2])
                    };
                    let (mut g0, mut g1) = ([$grp_zero(); 2], [$grp_zero(); 2]);

                    macro_rules! term {
                        (init, $acc:ident, $g:ident, $grp_idx:literal, $terms:expr, $vec:literal, $lane:literal) => {{
                            let (terms, w) = ($terms, weights[$vec]);
                            if NARROW {
                                $g[$grp_idx] = $grp_mul::<$lane>(terms, w);
                            } else {
                                $acc_mac_i32::<$lane>(&mut $acc, terms, w);
                            }
                        }};
                        (add, $acc:ident, $g:ident, $grp_idx:literal, $terms:expr, $vec:literal, $lane:literal) => {{
                            let (terms, w) = ($terms, weights[$vec]);
                            if NARROW {
                                $g[$grp_idx] = $grp_mla::<$lane>($g[$grp_idx], terms, w);
                            } else {
                                $acc_mac_i32::<$lane>(&mut $acc, terms, w);
                            }
                        }};
                    }

                    let (c12, c42) = (lc(1, 2), lc(4, 2));
                    term!(init, acc0, g0, 0, S::$add_pair(t, c32, c12), 0, 0);
                    term!(init, acc1, g1, 0, S::$add_pair(t, c42, c22), 0, 0);
                    let (c02, c52) = (lc(0, 2), lc(5, 2));
                    term!(add, acc0, g0, 0, S::$add_pair(t, c42, c02), 0, 4);
                    term!(add, acc1, g1, 0, S::$add_pair(t, c52, c12), 0, 4);

                    term!(init, acc0, g0, 1, S::$add_pair(t, lc(2, 4), lc(2, 0)), 0, 5);
                    term!(init, acc1, g1, 1, S::$add_pair(t, lc(3, 4), lc(3, 0)), 0, 5);

                    let (c21, c23, c31, c33) = (lc(2, 1), lc(2, 3), lc(3, 1), lc(3, 3));
                    term!(add, acc0, g0, 1, S::$add_pair(t, c23, c21), 0, 1);
                    term!(add, acc1, g1, 1, S::$add_pair(t, c33, c31), 0, 1);
                    let (c11, c43) = (lc(1, 1), lc(4, 3));
                    term!(add, acc0, g0, 0, S::$add_pair(t, c33, c11), 0, 2);
                    term!(add, acc1, g1, 0, S::$add_pair(t, c43, c21), 0, 2);
                    let (c13, c41) = (lc(1, 3), lc(4, 1));
                    term!(add, acc0, g0, 1, S::$add_pair(t, c13, c31), 0, 3);
                    term!(add, acc1, g1, 1, S::$add_pair(t, c23, c41), 0, 3);

                    if let Some(luma_rows) = &luma_rows {
                        let Some(lg) = group6::<u16, $reach>(luma_rows, c) else {
                            return false;
                        };
                        let ll = |row: usize, col: usize| $load_luma(t, &lg, row, col);

                        let y12 = ll(1, 2);
                        term!(add, acc0, g0, 1, y12, 0, 7);
                        if LUMA_TAPS == 12 {
                            term!(add, acc1, g1, 1, y12, 1, 7);
                        }
                        let y42 = ll(4, 2);
                        term!(add, acc1, g1, 0, y42, 0, 6);
                        if LUMA_TAPS == 12 {
                            term!(add, acc0, g0, 0, y42, 1, 6);
                        }
                        let y23 = ll(2, 3);
                        term!(add, acc0, g0, 0, y23, 1, 0);
                        if LUMA_TAPS == 12 {
                            term!(add, acc1, g1, 0, y23, 1, 4);
                        }
                        let y21 = ll(2, 1);
                        term!(add, acc0, g0, 1, y21, 1, 1);
                        if LUMA_TAPS == 12 {
                            term!(add, acc1, g1, 1, y21, 1, 3);
                        }
                        let y33 = ll(3, 3);
                        term!(add, acc1, g1, 0, y33, 1, 0);
                        if LUMA_TAPS == 12 {
                            term!(add, acc0, g0, 0, y33, 1, 2);
                        }
                        let y31 = ll(3, 1);
                        term!(add, acc1, g1, 1, y31, 1, 1);
                        if LUMA_TAPS == 12 {
                            term!(add, acc0, g0, 1, y31, 1, 5);
                        }
                        if LUMA_TAPS == 12 {
                            term!(add, acc0, g0, 1, ll(0, 2), 1, 7);
                            term!(add, acc1, g1, 0, ll(5, 2), 1, 6);
                            term!(add, acc0, g0, 1, ll(1, 1), 1, 3);
                            term!(add, acc0, g0, 0, ll(1, 3), 1, 4);
                            term!(add, acc1, g1, 1, ll(4, 1), 1, 5);
                            term!(add, acc1, g1, 0, ll(4, 3), 1, 2);
                            term!(add, acc0, g0, 0, ll(2, 4), 2, 0);
                            term!(add, acc0, g0, 1, ll(2, 0), 2, 1);
                            term!(add, acc1, g1, 0, ll(3, 4), 2, 0);
                            term!(add, acc1, g1, 1, ll(3, 0), 2, 1);
                        }

                        let (y22, y32) = (ll(2, 2), ll(3, 2));
                        term!(add, acc1, g1, 1, y22, 0, 7);
                        term!(add, acc0, g0, 0, y32, 0, 6);
                        if NARROW {
                            acc0 = $acc_init(S::$widen_chroma(t, lc(2, 2)), weights[2]);
                            acc1 = $acc_init(S::$widen_chroma(t, lc(3, 2)), weights[2]);
                        }
                        $acc_mac_center(&mut acc0, y22, weights[2]);
                        $acc_mac_center(&mut acc1, y32, weights[2]);
                    } else if NARROW {
                        acc0 = $acc_init(S::$widen_chroma(t, lc(2, 2)), weights[2]);
                        acc1 = $acc_init(S::$widen_chroma(t, lc(3, 2)), weights[2]);
                    }

                    if NARROW {
                        $fold_narrow(&mut acc0, g0);
                        $fold_narrow(&mut acc1, g1);
                    }
                    if !$finish_store::<S>(t, out0, c, acc0, max)
                        || !$finish_store::<S>(t, out1, c, acc1, max)
                    {
                        return false;
                    }
                    c += $step;
                }
            }
            true
        }
    };
}

#[inline]
#[target_feature(enable = "neon")]
fn filter_single16<S: NeonChromaSample, const LUMA_TAPS: usize>(
    t: Neon,
    (output, output_stride): (&mut [S], usize),
    (width, height): (usize, usize),
    chroma: &[&[S]],
    luma: Plane<'_>,
    weights: [int16x8_t; 3],
    max_sample: u16,
) -> bool {
    let row_reach = width + 2 * R;
    let max = vdupq_n_u16(max_sample);
    let tap = |offset: isize| R.wrapping_add_signed(offset);
    for r in 0..height {
        let start = r * output_stride;
        let (Some(target), Some(chroma_rows)) = (
            output.get_mut(start..start + width),
            window5::<S>(chroma, r, row_reach),
        ) else {
            return false;
        };
        let luma_rows = if LUMA_TAPS > 0 {
            match window5::<u16>(luma, r, row_reach) {
                Some(rows) => Some(rows),
                None => return false,
            }
        } else {
            None
        };
        let mut c = 0;
        while c < width {
            c = c.min(width - 16);
            let Some(cg) = group5::<S, REACH16>(&chroma_rows, c) else {
                return false;
            };
            let mut acc = acc16_init(S::widen16(t, S::load16(t, &cg, R, R)), weights[2]);
            let pair = |idx: usize| {
                let (dy, dx, _) = WIENER_NS_CONFIG_UV_PAIRS[idx];
                let p = S::load16(t, &cg, tap(dy), tap(dx));
                let q = S::load16(t, &cg, tap(-dy), tap(-dx));
                S::add_pair16(t, p, q)
            };
            acc16_mac_i32::<0>(&mut acc, pair(0), weights[0]);
            acc16_mac_i32::<1>(&mut acc, pair(1), weights[0]);
            acc16_mac_i32::<2>(&mut acc, pair(2), weights[0]);
            acc16_mac_i32::<3>(&mut acc, pair(3), weights[0]);
            acc16_mac_i32::<4>(&mut acc, pair(4), weights[0]);
            acc16_mac_i32::<5>(&mut acc, pair(5), weights[0]);
            if let Some(luma_rows) = &luma_rows {
                let Some(lg) = group5::<u16, REACH16>(luma_rows, c) else {
                    return false;
                };
                let luma_tap = |idx: usize| {
                    let (dy, dx, _) = WIENER_NS_CONFIG_UV[idx];
                    load_u16_16(t, &lg, tap(dy), tap(dx))
                };
                acc16_mac_center(&mut acc, load_u16_16(t, &lg, R, R), weights[2]);
                acc16_mac_i32::<6>(&mut acc, luma_tap(0), weights[0]);
                acc16_mac_i32::<7>(&mut acc, luma_tap(1), weights[0]);
                acc16_mac_i32::<0>(&mut acc, luma_tap(2), weights[1]);
                acc16_mac_i32::<1>(&mut acc, luma_tap(3), weights[1]);
                if LUMA_TAPS == 12 {
                    acc16_mac_i32::<2>(&mut acc, luma_tap(4), weights[1]);
                    acc16_mac_i32::<3>(&mut acc, luma_tap(5), weights[1]);
                    acc16_mac_i32::<4>(&mut acc, luma_tap(6), weights[1]);
                    acc16_mac_i32::<5>(&mut acc, luma_tap(7), weights[1]);
                    acc16_mac_i32::<6>(&mut acc, luma_tap(8), weights[1]);
                    acc16_mac_i32::<7>(&mut acc, luma_tap(9), weights[1]);
                    acc16_mac_i32::<0>(&mut acc, luma_tap(10), weights[2]);
                    acc16_mac_i32::<1>(&mut acc, luma_tap(11), weights[2]);
                }
            }
            if !finish16_store::<S>(t, target, c, acc, max) {
                return false;
            }
            c += 16;
        }
    }
    true
}

#[inline]
#[target_feature(enable = "neon")]
fn acc16_zero() -> [int32x4_t; 4] {
    [vdupq_n_s32(0); 4]
}

#[inline]
#[target_feature(enable = "neon")]
fn acc16_init(center: [int16x8_t; 2], w2: int16x8_t) -> [int32x4_t; 4] {
    [
        vmull_laneq_s16::<2>(vget_low_s16(center[0]), w2),
        vmull_high_laneq_s16::<2>(center[0], w2),
        vmull_laneq_s16::<2>(vget_low_s16(center[1]), w2),
        vmull_high_laneq_s16::<2>(center[1], w2),
    ]
}

#[inline]
#[target_feature(enable = "neon")]
fn acc16_mac_center(acc: &mut [int32x4_t; 4], terms: [int16x8_t; 2], w2: int16x8_t) {
    acc16_mac_i32::<3>(acc, terms, w2);
}

#[inline]
#[target_feature(enable = "neon")]
fn acc16_mac_i32<const L: i32>(acc: &mut [int32x4_t; 4], [s0, s1]: [int16x8_t; 2], w: int16x8_t) {
    acc[0] = vmlal_laneq_s16::<L>(acc[0], vget_low_s16(s0), w);
    acc[1] = vmlal_high_laneq_s16::<L>(acc[1], s0, w);
    acc[2] = vmlal_laneq_s16::<L>(acc[2], vget_low_s16(s1), w);
    acc[3] = vmlal_high_laneq_s16::<L>(acc[3], s1, w);
}

#[inline]
#[target_feature(enable = "neon")]
fn grp16_zero() -> [int16x8_t; 2] {
    [vdupq_n_s16(0); 2]
}

#[inline]
#[target_feature(enable = "neon")]
fn grp16_mul<const L: i32>([s0, s1]: [int16x8_t; 2], w: int16x8_t) -> [int16x8_t; 2] {
    [vmulq_laneq_s16::<L>(s0, w), vmulq_laneq_s16::<L>(s1, w)]
}

#[inline]
#[target_feature(enable = "neon")]
fn grp16_mla<const L: i32>(
    acc: [int16x8_t; 2],
    [s0, s1]: [int16x8_t; 2],
    w: int16x8_t,
) -> [int16x8_t; 2] {
    [
        vmlaq_laneq_s16::<L>(acc[0], s0, w),
        vmlaq_laneq_s16::<L>(acc[1], s1, w),
    ]
}

#[inline]
#[target_feature(enable = "neon")]
fn fold16_narrow(acc: &mut [int32x4_t; 4], [g0, g1]: [[int16x8_t; 2]; 2]) {
    acc[0] = vaddq_s32(acc[0], vaddl_s16(vget_low_s16(g0[0]), vget_low_s16(g1[0])));
    acc[1] = vaddq_s32(acc[1], vaddl_high_s16(g0[0], g1[0]));
    acc[2] = vaddq_s32(acc[2], vaddl_s16(vget_low_s16(g0[1]), vget_low_s16(g1[1])));
    acc[3] = vaddq_s32(acc[3], vaddl_high_s16(g0[1], g1[1]));
}

#[inline]
#[target_feature(enable = "neon")]
fn finish16_store<S: NeonChromaSample>(
    t: Neon,
    target: &mut [S],
    c: usize,
    acc: [int32x4_t; 4],
    max: uint16x8_t,
) -> bool {
    let narrow = |a, b| vminq_u16(vqrshrun_high_n_s32::<7>(vqrshrun_n_s32::<7>(a), b), max);
    S::store16(t, target, c, narrow(acc[0], acc[1]), narrow(acc[2], acc[3]))
}

#[inline]
#[target_feature(enable = "neon")]
fn acc8_zero() -> [int32x4_t; 2] {
    [vdupq_n_s32(0); 2]
}

#[inline]
#[target_feature(enable = "neon")]
fn acc8_init(center: int16x8_t, w2: int16x8_t) -> [int32x4_t; 2] {
    [
        vmull_laneq_s16::<2>(vget_low_s16(center), w2),
        vmull_high_laneq_s16::<2>(center, w2),
    ]
}

#[inline]
#[target_feature(enable = "neon")]
fn acc8_mac_center(acc: &mut [int32x4_t; 2], terms: int16x8_t, w2: int16x8_t) {
    acc8_mac_i32::<3>(acc, terms, w2);
}

#[inline]
#[target_feature(enable = "neon")]
fn acc8_mac_i32<const L: i32>(acc: &mut [int32x4_t; 2], s0: int16x8_t, w: int16x8_t) {
    acc[0] = vmlal_laneq_s16::<L>(acc[0], vget_low_s16(s0), w);
    acc[1] = vmlal_high_laneq_s16::<L>(acc[1], s0, w);
}

#[inline]
#[target_feature(enable = "neon")]
fn grp8_zero() -> int16x8_t {
    vdupq_n_s16(0)
}

#[inline]
#[target_feature(enable = "neon")]
fn grp8_mul<const L: i32>(s0: int16x8_t, w: int16x8_t) -> int16x8_t {
    vmulq_laneq_s16::<L>(s0, w)
}

#[inline]
#[target_feature(enable = "neon")]
fn grp8_mla<const L: i32>(acc: int16x8_t, s0: int16x8_t, w: int16x8_t) -> int16x8_t {
    vmlaq_laneq_s16::<L>(acc, s0, w)
}

#[inline]
#[target_feature(enable = "neon")]
fn fold8_narrow(acc: &mut [int32x4_t; 2], [g0, g1]: [int16x8_t; 2]) {
    acc[0] = vaddq_s32(acc[0], vaddl_s16(vget_low_s16(g0), vget_low_s16(g1)));
    acc[1] = vaddq_s32(acc[1], vaddl_high_s16(g0, g1));
}

#[inline]
#[target_feature(enable = "neon")]
fn finish8_store<S: NeonChromaSample>(
    t: Neon,
    target: &mut [S],
    c: usize,
    acc: [int32x4_t; 2],
    max: uint16x8_t,
) -> bool {
    let vals = vminq_u16(
        vqrshrun_high_n_s32::<7>(vqrshrun_n_s32::<7>(acc[0]), acc[1]),
        max,
    );
    S::store8(t, target, c, vals)
}

define_filter_pairs!(
    filter_pairs16,
    16,
    REACH16,
    load16,
    widen16,
    add_pair16,
    load_u16_16,
    acc16_zero,
    acc16_init,
    acc16_mac_center,
    acc16_mac_i32,
    grp16_zero,
    grp16_mul,
    grp16_mla,
    fold16_narrow,
    finish16_store
);

define_filter_pairs!(
    filter_pairs8,
    8,
    REACH8,
    load8,
    widen8,
    add_pair8,
    load_u16_8,
    acc8_zero,
    acc8_init,
    acc8_mac_center,
    acc8_mac_i32,
    grp8_zero,
    grp8_mul,
    grp8_mla,
    fold8_narrow,
    finish8_store
);
