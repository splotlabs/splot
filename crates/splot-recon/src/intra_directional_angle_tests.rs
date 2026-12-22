// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::oracle::{middle_oracle, one_sided_oracle};
use super::*;
use crate::intra_edge_filter::{INTRA_EDGE_KERNEL, apply_intra_edge_filter_with as filter_edge};
use BitDepth::{Eight as B8, Ten as B10};
use IntraDirectionalAngleEdges as OneE;
use IntraDirectionalAngleIdifEdges as OneIe;
use IntraMiddleDirectionalAngleEdges as MidE;
use IntraMiddleDirectionalAngleIdifEdges as MidIe;
use IntraMiddleDirectionalAngleIdifMrlEdges as MidMe;
use predict_intra_directional_angle_rect_into_with as one_p;
use predict_intra_directional_angle_rect_one_sided_idif_into_with as one_idif;
use predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with as one_mrl;
use predict_intra_middle_directional_angle_rect_idif_into_with as mid_idif;
use predict_intra_middle_directional_angle_rect_idif_mrl_into_with as mid_mrl;
use predict_intra_middle_directional_angle_rect_into_with as mid_p;

fn rect(lw: u8, lh: u8) -> IntraRectBlockSize {
    IntraRectBlockSize::new(lw, lh).unwrap()
}

pub(super) fn fill_edge(len: usize, max: u16, kind: usize, seed: &mut u64) -> Vec<u16> {
    (0..len)
        .map(|i| match kind {
            0 => 0,
            1 => max,
            2 => max * u16::from(i & 1 != 0),
            _ => {
                *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                ((*seed >> 32) as u16) % (max + 1)
            }
        })
        .collect()
}

fn check_rows<T: ReconSample>(out: &[T], want: &[u16], bw: usize, bh: usize, st: usize) {
    for row in 0..bh {
        assert!(
            out[row * st..row * st + bw]
                .iter()
                .map(|sv| sv.to_u16())
                .eq(want[row * bw..(row + 1) * bw].iter().copied())
        );
    }
}

#[test]
fn one_sided_and_middle_bilinear_and_idif_match_oracle() {
    let (be, mut seed) = (crate::test_backend(), 0x9e37_79b9_7f4a_7c15u64);
    let shapes = [
        (2, 2),
        (2, 3),
        (3, 2),
        (3, 3),
        (2, 4),
        (4, 2),
        (4, 4),
        (5, 4),
        (6, 4),
        (3, 5),
        (4, 6),
        (5, 5),
        (6, 6),
    ];
    for (case, (ang, (lw, lh))) in (3..90)
        .chain(181..=267)
        .filter_map(|pa| IntraDirectionalAngle::try_from_p_angle(pa).ok())
        .flat_map(|ang| shapes.map(|shape| (ang, shape)))
        .enumerate()
    {
        let sz = rect(lw, lh);
        let (bw, bh, st, kind) = (sz.width(), sz.height(), sz.width() + 3, case % 4);
        for bd in [B8, B10] {
            let edge = fill_edge(bw + bh, bd.max_sample(), kind, &mut seed);
            let want = one_sided_oracle(bd, sz, ang, &edge, false, 0);
            let mut out = vec![0u16; st * bh];
            let mk_e = if ang.uses_above_edge() {
                OneE::above(&edge)
            } else {
                OneE::left(&edge)
            };
            one_p(be, bd, sz, ang, mk_e, &mut out, st).unwrap();
            check_rows(&out, &want, bw, bh, st);
            if bd == B8 {
                let (e8, mut o8): (Vec<u8>, _) =
                    (edge.iter().map(|&v| v as u8).collect(), vec![0u8; st * bh]);
                let mk8 = if ang.uses_above_edge() {
                    OneE::above(&e8)
                } else {
                    OneE::left(&e8)
                };
                one_p(be, bd, sz, ang, mk8, &mut o8, st).unwrap();
                check_rows(&o8, &want, bw, bh, st);
            }
            for mrl in [0usize, 2] {
                if mrl == 2 && (bw > 16 || bh > 16) {
                    continue;
                }
                let (len, kind) = (bw + bh + 2 + 2 * mrl, (kind + mrl) % 4);
                let mut ie = fill_edge(len, bd.max_sample(), kind, &mut seed);
                ie.extend([ie[len - 1]; 2]);
                let ed = if ang.uses_above_edge() {
                    OneIe::above(&ie)
                } else {
                    OneIe::left(&ie)
                };
                if mrl == 0 {
                    one_idif(be, bd, sz, ang, ed, &mut out, st).unwrap();
                } else {
                    one_mrl(be, bd, sz, ang, ed, mrl, &mut out, st).unwrap();
                }
                check_rows(
                    &out,
                    &one_sided_oracle(bd, sz, ang, &ie, true, mrl),
                    bw,
                    bh,
                    st,
                );
            }
        }
    }
    for (case, (ang, (lw, lh))) in (91..180)
        .filter_map(|pa| IntraMiddleDirectionalAngle::try_from_p_angle(pa).ok())
        .flat_map(|ang| shapes.map(|shape| (ang, shape)))
        .enumerate()
    {
        let sz = rect(lw, lh);
        let (bw, bh, st, kind) = (sz.width(), sz.height(), sz.width() + 3, case % 4);
        for bd in [B8, B10] {
            let max = bd.max_sample();
            let (lt, ab) = (
                fill_edge(bh + 1, max, kind, &mut seed),
                fill_edge(bw + 1, max, (kind + 1) % 4, &mut seed),
            );
            let (want, mut out) = (
                middle_oracle(bd, sz, ang, &lt, &ab, false, 0),
                vec![0u16; st * bh],
            );
            mid_p(be, bd, sz, ang, MidE::both(&lt, &ab), &mut out, st).unwrap();
            check_rows(&out, &want, bw, bh, st);
            if bd == B8 {
                let (l8, a8, mut o8): (Vec<u8>, Vec<u8>, _) = (
                    lt.iter().map(|&v| v as u8).collect(),
                    ab.iter().map(|&v| v as u8).collect(),
                    vec![0u8; st * bh],
                );
                mid_p(be, bd, sz, ang, MidE::both(&l8, &a8), &mut o8, st).unwrap();
                check_rows(&o8, &want, bw, bh, st);
            }
            for mrl in [0usize, 2] {
                if mrl == 2 && (bw > 16 || bh > 16) {
                    continue;
                }
                let (il, ia) = (
                    fill_edge(bh + mrl + 4, max, (kind + mrl) % 4, &mut seed),
                    fill_edge(bw + mrl + 4, max, (kind + mrl + 1) % 4, &mut seed),
                );
                if mrl == 0 {
                    mid_idif(be, bd, sz, ang, MidIe::both(&il, &ia), &mut out, st).unwrap();
                } else {
                    mid_mrl(be, bd, sz, ang, MidMe::both(&il, &ia), mrl, &mut out, st).unwrap();
                }
                check_rows(
                    &out,
                    &middle_oracle(bd, sz, ang, &il, &ia, true, mrl),
                    bw,
                    bh,
                    st,
                );
            }
        }
    }
}

#[test]
fn directional_validation_and_edge_filter_invariants() {
    let (be, s4, mut o8, mut o16) = (crate::test_backend(), rect(2, 2), [0u8; 16], [0u16; 16]);
    assert!(
        [0, 90, 91, 180, 270]
            .iter()
            .all(|&pa| IntraDirectionalAngle::try_from_p_angle(pa).is_err())
    );
    assert!(
        [89, 90, 180, 181]
            .iter()
            .all(|&pa| IntraMiddleDirectionalAngle::try_from_p_angle(pa).is_err())
    );
    let ab = OneE::above(&[1u8; 8]);
    for (bd, ed, len, st) in [
        (B8, OneE::left(&[1; 8]), 16, 4),
        (B8, OneE::above(&[1; 7]), 16, 4),
        (B10, ab, 16, 4),
        (B8, ab, 15, 4),
        (B8, ab, 16, 3),
    ] {
        assert!(
            one_p(
                be,
                bd,
                s4,
                IntraDirectionalAngle::D45,
                ed,
                &mut o8[..len],
                st
            )
            .is_err()
        );
    }
    assert!(
        one_p(
            be,
            B8,
            s4,
            IntraDirectionalAngle::D45,
            OneE::above(&[300u16; 8]),
            &mut o16,
            4
        )
        .is_err()
    );
    assert!(
        one_idif(
            be,
            B8,
            s4,
            IntraDirectionalAngle::D203,
            OneIe::above(&[1; 12]),
            &mut o8,
            4
        )
        .is_err()
    );
    assert!(
        mid_p(
            be,
            B8,
            s4,
            IntraMiddleDirectionalAngle::D135,
            MidE::new(None, Some(&[1; 8])),
            &mut o8,
            4
        )
        .is_err()
    );
    assert!(
        mid_p(
            be,
            B8,
            s4,
            IntraMiddleDirectionalAngle::D135,
            MidE::both(&[300u16; 8], &[1; 8]),
            &mut o16,
            4
        )
        .is_err()
    );
    assert!(
        mid_idif(
            be,
            B8,
            s4,
            IntraMiddleDirectionalAngle::D135,
            MidIe::both(&[1u8; 4], &[1u8; 10]),
            &mut o8,
            4
        )
        .is_err()
    );
    assert_eq!(
        filter_intra_edge_corner(10, 20, 30),
        ((10 * 5 + 20 * 6 + 30 * 5 + 8) >> 4) as u16
    );
    for sz in [0usize, 1, 2, 5, 16, 17, 33, 65] {
        for sv in 0..=3u8 {
            let src: Vec<u16> = (0..sz + 2).map(|i| ((i * 73 + 11) % 1024) as u16).collect();
            let (mut got, mut want) = (src.clone(), src.clone());
            filter_edge(be, &mut got, sz, sv).unwrap();
            if sv > 0 && sz >= 2 {
                let kn = INTRA_EDGE_KERNEL[usize::from(sv - 1)];
                for i in 1..sz {
                    let sum: i32 = (0..5)
                        .map(|j| {
                            kn[j]
                                * i32::from(
                                    src[(i as isize + j as isize - 2).clamp(0, (sz - 1) as isize)
                                        as usize],
                                )
                        })
                        .sum();
                    want[i] = ((sum + 8) >> 4) as u16;
                }
            }
            assert_eq!(got, want);
        }
    }
    let mut edge = [1u8; 4];
    assert!(filter_edge(be, &mut edge, 5, 1).is_err() && filter_edge(be, &mut edge, 4, 4).is_err());
}

#[cfg(target_arch = "x86_64")]
#[test]
fn directional_avx512_matches_avx2_across_block_shapes() {
    let Some(_v4) = crate::wide_kernels::test_support::native_avx512() else {
        return;
    };
    {
        let be = crate::test_backend();
        let resolved = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512)
            .expect("avx512 host");
        let avx2 = KernelSelection::default();
        let avx512 = KernelSelection::of(resolved);
        let mut seed = 0xCAFE_BABEu64;
        for (lw, lh) in [(4, 4), (5, 4), (4, 5), (5, 5), (6, 4), (4, 6), (6, 6)] {
            let sz = rect(lw, lh);
            let (bw, bh) = (sz.width(), sz.height());
            let st = bw + 5;
            for bd in [B8, B10] {
                let max = bd.max_sample();
                let edge16 = fill_edge(bw + bh + 6, max, 3, &mut seed);
                let edge8: Vec<u8> = edge16.iter().map(|&v| v as u8).collect();
                for pa in [67u16, 203u16] {
                    let ang = IntraDirectionalAngle::try_from_p_angle(pa).unwrap();
                    let (mut g16, mut w16) = (vec![0u16; st * bh], vec![0u16; st * bh]);
                    let e_bil = if ang.uses_above_edge() {
                        OneE::above(&edge16[..bw + bh])
                    } else {
                        OneE::left(&edge16[..bw + bh])
                    };
                    predict_intra_directional_angle_rect_into_with_kernels(
                        be, avx512, bd, sz, ang, e_bil, &mut g16, st,
                    )
                    .unwrap();
                    predict_intra_directional_angle_rect_into_with_kernels(
                        be, avx2, bd, sz, ang, e_bil, &mut w16, st,
                    )
                    .unwrap();
                    assert_eq!(g16, w16, "one-sided bil u16 {bw}x{bh} pa={pa}");
                    let e_idif = if ang.uses_above_edge() {
                        OneIe::above(&edge16[..bw + bh + 4])
                    } else {
                        OneIe::left(&edge16[..bw + bh + 4])
                    };
                    predict_intra_directional_angle_rect_one_sided_idif_into_with_kernels(
                        be, avx512, bd, sz, ang, e_idif, &mut g16, st,
                    )
                    .unwrap();
                    predict_intra_directional_angle_rect_one_sided_idif_into_with_kernels(
                        be, avx2, bd, sz, ang, e_idif, &mut w16, st,
                    )
                    .unwrap();
                    assert_eq!(g16, w16, "one-sided idif u16 {bw}x{bh} pa={pa}");
                    if bd == B8 {
                        let (mut g8, mut w8) = (vec![0u8; st * bh], vec![0u8; st * bh]);
                        let e_bil8 = if ang.uses_above_edge() {
                            OneE::above(&edge8[..bw + bh])
                        } else {
                            OneE::left(&edge8[..bw + bh])
                        };
                        predict_intra_directional_angle_rect_into_with_kernels(
                            be, avx512, bd, sz, ang, e_bil8, &mut g8, st,
                        )
                        .unwrap();
                        predict_intra_directional_angle_rect_into_with_kernels(
                            be, avx2, bd, sz, ang, e_bil8, &mut w8, st,
                        )
                        .unwrap();
                        assert_eq!(g8, w8, "one-sided bil u8 {bw}x{bh} pa={pa}");
                        let e_idif8 = if ang.uses_above_edge() {
                            OneIe::above(&edge8[..bw + bh + 4])
                        } else {
                            OneIe::left(&edge8[..bw + bh + 4])
                        };
                        predict_intra_directional_angle_rect_one_sided_idif_into_with_kernels(
                            be, avx512, bd, sz, ang, e_idif8, &mut g8, st,
                        )
                        .unwrap();
                        predict_intra_directional_angle_rect_one_sided_idif_into_with_kernels(
                            be, avx2, bd, sz, ang, e_idif8, &mut w8, st,
                        )
                        .unwrap();
                        assert_eq!(g8, w8, "one-sided idif u8 {bw}x{bh} pa={pa}");
                    }
                }
                let left16 = fill_edge(bh + 6, max, 3, &mut seed);
                let above16 = fill_edge(bw + 6, max, 3, &mut seed);
                let left8: Vec<u8> = left16.iter().map(|&v| v as u8).collect();
                let above8: Vec<u8> = above16.iter().map(|&v| v as u8).collect();
                for ang in [
                    IntraMiddleDirectionalAngle::D113,
                    IntraMiddleDirectionalAngle::D135,
                    IntraMiddleDirectionalAngle::D157,
                ] {
                    let (mut g16, mut w16) = (vec![0u16; st * bh], vec![0u16; st * bh]);
                    predict_intra_middle_directional_angle_rect_into_with_kernels(
                        be,
                        avx512,
                        bd,
                        sz,
                        ang,
                        MidE::both(&left16[..=bh], &above16[..=bw]),
                        &mut g16,
                        st,
                    )
                    .unwrap();
                    predict_intra_middle_directional_angle_rect_into_with_kernels(
                        be,
                        avx2,
                        bd,
                        sz,
                        ang,
                        MidE::both(&left16[..=bh], &above16[..=bw]),
                        &mut w16,
                        st,
                    )
                    .unwrap();
                    assert_eq!(g16, w16, "middle bil u16 {bw}x{bh} {ang:?}");
                    predict_intra_middle_directional_angle_rect_idif_into_with_kernels(
                        be,
                        avx512,
                        bd,
                        sz,
                        ang,
                        MidIe::both(&left16[..bh + 4], &above16[..bw + 4]),
                        &mut g16,
                        st,
                    )
                    .unwrap();
                    predict_intra_middle_directional_angle_rect_idif_into_with_kernels(
                        be,
                        avx2,
                        bd,
                        sz,
                        ang,
                        MidIe::both(&left16[..bh + 4], &above16[..bw + 4]),
                        &mut w16,
                        st,
                    )
                    .unwrap();
                    assert_eq!(g16, w16, "middle idif u16 {bw}x{bh} {ang:?}");
                    if bd == B8 {
                        let (mut g8, mut w8) = (vec![0u8; st * bh], vec![0u8; st * bh]);
                        predict_intra_middle_directional_angle_rect_idif_into_with_kernels(
                            be,
                            avx512,
                            bd,
                            sz,
                            ang,
                            MidIe::both(&left8[..bh + 4], &above8[..bw + 4]),
                            &mut g8,
                            st,
                        )
                        .unwrap();
                        predict_intra_middle_directional_angle_rect_idif_into_with_kernels(
                            be,
                            avx2,
                            bd,
                            sz,
                            ang,
                            MidIe::both(&left8[..bh + 4], &above8[..bw + 4]),
                            &mut w8,
                            st,
                        )
                        .unwrap();
                        assert_eq!(g8, w8, "middle idif u8 {bw}x{bh} {ang:?}");
                    }
                }
            }
        }
    }
}
