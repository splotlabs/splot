// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CDF selection-bounds validation and row lifecycle helpers.

use fearless_simd::{Simd, SimdBase, i16x16, mask16x16, prelude::*, u16x16};
use splot_core::symbol::CDF_COUNT_SHIFT;

use super::{
    CDF_PROB_SCALE, CdfSelectorAxis, DO_SPLIT_PLANE_CONTEXTS, DO_SQUARE_SPLIT_VALID_PLANE_CONTEXTS,
    TX_FSC_CONTEXTS, TX_IS_INTER_CONTEXTS, TileCdfArray, TileCdfError,
};

const COUNT_STEP: u16 = 1 << CDF_COUNT_SHIFT;
const LANE_BITS: [u16; 16] = [
    1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768,
];

crate_getters! {
    pub(crate) fn checked_plane(arr: TileCdfArray, ps: usize) -> Result<usize, TileCdfError> => checked_context(arr, CdfSelectorAxis::PlaneStart, ps, DO_SPLIT_PLANE_CONTEXTS);
    pub(crate) fn checked_square_split_plane(ps: usize) -> Result<usize, TileCdfError> => checked_context(TileCdfArray::DoSquareSplit, CdfSelectorAxis::PlaneStart, ps, DO_SQUARE_SPLIT_VALID_PLANE_CONTEXTS);
    pub(crate) fn checked_tx_mode(arr: TileCdfArray, fsc: usize, inter: usize) -> Result<(usize, usize), TileCdfError> => Ok((checked_context(arr, CdfSelectorAxis::FscMode, fsc, TX_FSC_CONTEXTS)?, checked_context(arr, CdfSelectorAxis::IsInter, inter, TX_IS_INTER_CONTEXTS)?));
    pub(crate) fn checked_context(arr: TileCdfArray, ax: CdfSelectorAxis, act: usize, max_ex: usize) -> Result<usize, TileCdfError> => if act >= max_ex { Err(TileCdfError::selector_out_of_range(arr, ax, act, max_ex)) } else { Ok(act) };
    pub(crate) const fn tx_partition_type_array(reduced: bool) -> TileCdfArray => if reduced { TileCdfArray::TxPartitionTypeReduced } else { TileCdfArray::TxPartitionType };
}

#[expect(clippy::inline_always, reason = "chunk+tail loop in CDF SIMD scope")]
#[inline(always)]
fn for_chunks<S: Simd>(
    simd: S,
    dst: &mut [u16],
    [s0, s1]: [&[u16]; 2],
    [m0, m1]: [&[u16]; 2],
    mut op: impl FnMut([u16x16<S>; 3], mask16x16<S>, mask16x16<S>) -> u16x16<S>,
) {
    let (bits, zero) = (u16x16::load_array(simd, LANE_BITS), u16x16::splat(simd, 0));
    let mask = |w| (u16x16::splat(simd, w) & bits).simd_ne(zero);
    let (dc, dt) = dst.as_chunks_mut::<16>();
    let ((ac, at), (bc, bt)) = (s0.as_chunks::<16>(), s1.as_chunks::<16>());
    let load = |chunk: &[u16; 16]| u16x16::load_array_ref(simd, chunk);
    for (idx, (dst_c, (&cm, &em))) in dc.iter_mut().zip(m0.iter().zip(m1)).enumerate() {
        let v0 = ac.get(idx).map_or(zero, load);
        let v1 = bc.get(idx).map_or(zero, load);
        op([load(dst_c), v0, v1], mask(cm), mask(em)).store_array(dst_c);
    }
    if !dt.is_empty()
        && let (Some(&cm), Some(&em)) = (m0.get(dc.len()), m1.get(dc.len()))
    {
        let tail_len = dt.len();
        let pad = |src: &[u16]| {
            let mut buf = [0u16; 16];
            let count = tail_len.min(src.len());
            buf[..count].copy_from_slice(&src[..count]);
            u16x16::load_array(simd, buf)
        };
        let mut out = [0u16; 16];
        op([pad(dt), pad(at), pad(bt)], mask(cm), mask(em)).store_array(&mut out);
        dt.copy_from_slice(&out[..tail_len]);
    }
}

/// For q = 2^shift, each probability subtracts floor((scale - x) / q).
/// This adds ceil(x / q) and subtracts scale / q. Counts round down.
/// EDGE folds three copies of the current store and a neighbour in one pass.
#[inline]
pub(super) fn average<const EDGE: bool, S: Simd>(
    simd: S,
    store: &mut [u16],
    tile: &[u16],
    masks: [&[u16]; 2],
    tile_num: u32,
    shift: u8,
) {
    debug_assert!(shift < 16);
    let sh = u32::from(shift & 15);
    splot_core::in_scope!(simd, {
        let splat = |v| u16x16::splat(simd, v);
        let (zero, one, rem) = (splat(0), splat(1), splat((1u16 << sh) - 1));
        let (low, cmask) = (splat(COUNT_STEP - 1), splat(!(COUNT_STEP - 1)));
        let prob = |x: u16x16<S>| (x >> sh) + (x & rem).simd_ne(zero).select(one, zero);
        let cnt = |x: u16x16<S>| (x >> sh) & cmask;
        let srcs = [tile, &[]];
        if EDGE {
            for_chunks(simd, store, srcs, masks, |[o, t, _], cm, em| {
                let (po, co) = (prob(o), cnt(o));
                let p = po + (po << 1) + prob(t);
                let c = co + (co << 1) + (o & low) + cnt(t);
                em.select(o, cm.select(c, p))
            });
        } else if tile_num == 0 {
            let init = u16x16::splat(simd, (CDF_PROB_SCALE - (CDF_PROB_SCALE >> sh)) as u16);
            for_chunks(simd, store, srcs, masks, |[o, t, _], cm, em| {
                em.select(o, cm.select((t & low) + cnt(t), init + prob(t)))
            });
        } else {
            let step = u16x16::splat(simd, (CDF_PROB_SCALE >> sh) as u16);
            for_chunks(simd, store, srcs, masks, |[o, t, _], cm, em| {
                em.select(o, cm.select(o + cnt(t), o - step + prob(t)))
            });
        }
    });
}

/// Split each probability at bit 3 to keep the signed difference in i16.
/// Only the remainder needs the rounding bias before the final shift.
pub(super) fn blend_cdf_store<S: Simd>(
    simd: S,
    store: &mut [u16],
    primary: &[u16],
    saved: &[u16],
    count_masks: &[u16],
) {
    splot_core::in_scope!(simd, {
        let seven = u16x16::splat(simd, 7);
        let (three, four) = (i16x16::splat(simd, 3), i16x16::splat(simd, 4));
        let diff = |a: u16x16<S>, b: u16x16<S>| a.bitcast::<i16x16<S>>() - b.bitcast::<i16x16<S>>();
        let (srcs, masks) = ([primary, saved], [count_masks; 2]);
        for_chunks(simd, store, srcs, masks, |[_, cur, old], cm, _| {
            let p = diff(old >> 3, cur >> 3) + ((diff(old & seven, cur & seven) + three) >> 3);
            let c = ((diff(old >> CDF_COUNT_SHIFT, cur >> CDF_COUNT_SHIFT) + four) >> 3)
                << CDF_COUNT_SHIFT;
            cur + cm.select(c, p).bitcast::<u16x16<S>>()
        });
    });
}

pub(super) fn scale_cdf_store<S: Simd>(simd: S, store: &mut [u16], count_masks: &[u16]) {
    splot_core::in_scope!(simd, {
        let step = u16x16::splat(simd, COUNT_STEP - 1);
        for_chunks(
            simd,
            store,
            [&[], &[]],
            [count_masks; 2],
            |[v, _, _], cm, _| {
                let c = v >> CDF_COUNT_SHIFT;
                cm.select((v & step) | (((c + (c << 1)) >> 2) << CDF_COUNT_SHIFT), v)
            },
        );
    });
}

#[cfg(any(debug_assertions, fuzzing, test))]
pub(super) fn cdf_store_valid(store: &[u16], bounds: &super::layout::RowLenBounds) -> bool {
    bounds.windows(2).enumerate().all(|(i, b)| {
        let n = super::layout::MIN_ROW_LEN + i;
        store[b[0]..b[1]].chunks_exact(n).all(|row| {
            let p = &row[..n - 2];
            p.is_sorted()
                && u32::from(p[n - 3]) <= CDF_PROB_SCALE
                && row[n - 2] >> CDF_COUNT_SHIFT <= 32
                && row[n - 1] == 0
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::layout::{RowLenBounds, cdf_layout, role_masks};
    use super::*;
    use splot_core::simd::{SimdBackend, SimdPolicy, resolve_backend};

    fn test_backends() -> Vec<SimdBackend> {
        let mut out = vec![crate::test_support::test_backend()];
        for policy in [SimdPolicy::Sse2, SimdPolicy::Avx2, SimdPolicy::Neon] {
            if let Ok(be) = resolve_backend(policy)
                && !out.contains(&be)
            {
                out.push(be);
            }
        }
        out
    }

    fn roles_for(len: usize, cm: &[u16], em: &[u16]) -> Vec<u8> {
        (0..len)
            .map(|i| {
                let b = 1u16 << (i & 15);
                if em[i >> 4] & b != 0 {
                    2
                } else {
                    u8::from(cm[i >> 4] & b != 0)
                }
            })
            .collect()
    }

    fn scalar_average<const EDGE: bool>(
        store: &mut [u16],
        tile: &[u16],
        roles: &[u8],
        tile_num: u32,
        shift: u8,
    ) {
        let prob = |x: u16| x.div_ceil(1 << shift);
        let cnt = |x: u16| (x >> shift) & !(COUNT_STEP - 1);
        for ((entry, &other), &role) in store.iter_mut().zip(tile).zip(roles) {
            let own = *entry;
            let (p, c) = if EDGE {
                (
                    prob(own).wrapping_mul(3),
                    cnt(own).wrapping_mul(3).wrapping_add(own % COUNT_STEP),
                )
            } else if tile_num == 0 {
                (
                    (CDF_PROB_SCALE - (CDF_PROB_SCALE >> shift)) as u16,
                    other % COUNT_STEP,
                )
            } else {
                (own.wrapping_sub((CDF_PROB_SCALE >> shift) as u16), own)
            };
            let val = if role == 1 {
                c.wrapping_add(cnt(other))
            } else {
                p.wrapping_add(prob(other))
            };
            *entry = if role == 2 { own } else { val };
        }
    }

    fn scalar_blend(store: &mut [u16], primary: &[u16], saved: &[u16], roles: &[u8]) {
        for (((entry, &cur), &old), &role) in store.iter_mut().zip(primary).zip(saved).zip(roles) {
            let delta = |sh: u32| (old >> sh) as i16 - (cur >> sh) as i16;
            let p = delta(3) + (((old & 7) as i16 - (cur & 7) as i16 + 3) >> 3);
            let c = ((delta(CDF_COUNT_SHIFT) + 4) >> 3) << CDF_COUNT_SHIFT;
            *entry = cur.wrapping_add_signed(if role == 1 { c } else { p });
        }
    }

    fn scalar_scale(store: &mut [u16], roles: &[u8]) {
        for (entry, &role) in store.iter_mut().zip(roles) {
            if role == 1 {
                let c = ((*entry >> CDF_COUNT_SHIFT) * 3) >> 2;
                *entry = *entry % COUNT_STEP + (c << CDF_COUNT_SHIFT);
            }
        }
    }

    fn shapes_bounds(shapes: &[(usize, usize)]) -> (usize, RowLenBounds, [u16; 4], [u16; 4]) {
        let mut padded = [(3, 0); 4];
        padded[..shapes.len()].copy_from_slice(shapes);
        let layout = cdf_layout(padded);
        let [cm, em] = role_masks::<4>(&layout.bounds);
        (layout.len, layout.bounds, cm, em)
    }

    fn pattern(len: usize, seed: u64) -> Vec<u16> {
        const EXTREMES: [u16; 8] = [0, 1, 127, 128, 32767, 32768, 65534, u16::MAX];
        let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
        (0..len)
            .map(|i| match seed {
                0 => 0,
                1 => u16::MAX,
                2 => {
                    if i & 1 == 0 {
                        0
                    } else {
                        u16::MAX
                    }
                }
                3 => EXTREMES[i % EXTREMES.len()],
                _ => {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u16
                }
            })
            .collect()
    }

    #[test]
    fn simd_cdf_bulk_ops_match_scalar_oracle_across_lengths_extremes_and_backends() {
        let cases: [&[(usize, usize)]; 9] = [
            &[(3, 1)],
            &[(7, 1)],
            &[(3, 2), (9, 1)],
            &[(4, 4)],
            &[(4, 2), (9, 1)],
            &[(3, 4), (4, 1), (5, 3)],
            &[(4, 2), (8, 3)],
            &[(4, 2), (3, 5), (9, 1), (4, 1)],
            &[(3, 3), (5, 4), (4, 5)],
        ];
        let expected_lens = [3, 7, 15, 16, 17, 31, 32, 36, 49];
        let backends = test_backends();
        for ((shapes, want_len), case_idx) in cases.into_iter().zip(expected_lens).zip(0u64..) {
            let (len, _, cm_arr, em_arr) = shapes_bounds(shapes);
            assert_eq!(len, want_len);
            let chunks = len.div_ceil(16);
            let (cm, em) = (&cm_arr[..chunks], &em_arr[..chunks]);
            let roles = roles_for(len, cm, em);
            for seed in 0..6u64 {
                let a = pattern(len, seed);
                let b = pattern(len, seed + 10 + case_idx);
                let mut ref_scale = a.clone();
                scalar_scale(&mut ref_scale, &roles);
                let mut ref_blend = vec![0xBEEFu16; len];
                scalar_blend(&mut ref_blend, &a, &b, &roles);
                for &be in &backends {
                    let mut got_scale = a.clone();
                    splot_core::with_simd!(be, s => scale_cdf_store(s, &mut got_scale, cm));
                    assert_eq!(
                        got_scale, ref_scale,
                        "scale len={len} seed={seed} be={be:?}"
                    );

                    let mut got_blend = vec![0xBEEFu16; len];
                    splot_core::with_simd!(be, s => blend_cdf_store(s, &mut got_blend, &a, &b, cm));
                    assert_eq!(
                        got_blend, ref_blend,
                        "blend len={len} seed={seed} be={be:?}"
                    );

                    for shift in 0..=12u8 {
                        for tile_num in [0, 1, 5] {
                            let (mut ref_avg, mut got_avg) = (a.clone(), a.clone());
                            scalar_average::<false>(&mut ref_avg, &b, &roles, tile_num, shift);
                            splot_core::with_simd!(be, s => average::<false, _>(s, &mut got_avg, &b, [cm, em], tile_num, shift));
                            assert_eq!(
                                got_avg, ref_avg,
                                "avg len={len} seed={seed} sh={shift} t={tile_num} be={be:?}"
                            );
                        }
                        let (mut ref_edge, mut got_edge) = (a.clone(), a.clone());
                        scalar_average::<true>(&mut ref_edge, &b, &roles, 0, shift);
                        splot_core::with_simd!(be, s => average::<true, _>(s, &mut got_edge, &b, [cm, em], 0, shift));
                        assert_eq!(
                            got_edge, ref_edge,
                            "edge len={len} seed={seed} sh={shift} be={be:?}"
                        );
                    }
                }
            }
        }
    }
}
