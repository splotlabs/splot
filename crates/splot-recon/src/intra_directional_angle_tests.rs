// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::oracle::{middle_oracle, one_sided_oracle};
use super::*;
use crate::intra_edge_filter::{INTRA_EDGE_KERNEL, apply_intra_edge_filter_with};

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

fn check_rows<T: ReconSample>(out: &[T], want: &[u16], w: usize, h: usize, stride: usize) {
    for r in 0..h {
        assert!(
            out[r * stride..r * stride + w]
                .iter()
                .map(|s| s.to_u16())
                .eq(want[r * w..(r + 1) * w].iter().copied())
        );
    }
}

#[test]
fn one_sided_and_middle_bilinear_and_idif_match_oracle() {
    fn mk<T: crate::format::ReconSample>(
        angle: IntraDirectionalAngle,
        e: &[T],
    ) -> IntraDirectionalAngleEdges<'_, T> {
        if angle.uses_above_edge() {
            IntraDirectionalAngleEdges::above(e)
        } else {
            IntraDirectionalAngleEdges::left(e)
        }
    }
    let b = crate::test_backend();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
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
    ];
    for (ai, angle) in (3..90)
        .chain(181..=267)
        .filter_map(|p| IntraDirectionalAngle::try_from_p_angle(p).ok())
        .enumerate()
    {
        let (lw, lh) = shapes[ai % shapes.len()];
        let sz = rect(lw, lh);
        let (w, h, st, kind) = (sz.width(), sz.height(), sz.width() + 3, ai % 4);
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let max = bd.max_sample();
            let edge = fill_edge(w + h, max, kind, &mut seed);
            let want = one_sided_oracle(bd, sz, angle, &edge, false, 0);
            let mut out = vec![0u16; st * h];
            predict_intra_directional_angle_rect_into_with(
                b,
                bd,
                sz,
                angle,
                mk(angle, &edge),
                &mut out,
                st,
            )
            .unwrap();
            check_rows(&out, &want, w, h, st);
            if bd == BitDepth::Eight {
                let (e8, mut o8): (Vec<u8>, _) =
                    (edge.iter().map(|&v| v as u8).collect(), vec![0u8; st * h]);
                predict_intra_directional_angle_rect_into_with(
                    b,
                    bd,
                    sz,
                    angle,
                    mk(angle, &e8),
                    &mut o8,
                    st,
                )
                .unwrap();
                check_rows(&o8, &want, w, h, st);
            }
            for mrl in [0usize, 2] {
                if mrl == 2 && (w > 16 || h > 16) {
                    continue;
                }
                let ie = fill_edge(w + h + 4 + 2 * mrl, max, (kind + mrl) % 4, &mut seed);
                let want = one_sided_oracle(bd, sz, angle, &ie, true, mrl);
                let mut out = vec![0u16; st * h];
                let e = if angle.uses_above_edge() {
                    IntraDirectionalAngleIdifEdges::above(&ie)
                } else {
                    IntraDirectionalAngleIdifEdges::left(&ie)
                };
                if mrl == 0 {
                    predict_intra_directional_angle_rect_one_sided_idif_into_with(
                        b, bd, sz, angle, e, &mut out, st,
                    )
                    .unwrap();
                } else {
                    predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with(
                        b, bd, sz, angle, e, mrl, &mut out, st,
                    )
                    .unwrap();
                }
                check_rows(&out, &want, w, h, st);
            }
        }
    }

    let mut seed = 0x517c_c1b7_2722_0a95u64;
    for (ai, angle) in (91..180)
        .filter_map(|p| IntraMiddleDirectionalAngle::try_from_p_angle(p).ok())
        .enumerate()
    {
        let (lw, lh) = shapes[ai % 8];
        let sz = rect(lw, lh);
        let (w, h, st, kind) = (sz.width(), sz.height(), sz.width() + 3, ai % 4);
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let max = bd.max_sample();
            let (left, above) = (
                fill_edge(h + 1, max, kind, &mut seed),
                fill_edge(w + 1, max, (kind + 1) % 4, &mut seed),
            );
            let want = middle_oracle(bd, sz, angle, &left, &above, false, 0);
            let mut out = vec![0u16; st * h];
            predict_intra_middle_directional_angle_rect_into_with(
                b,
                bd,
                sz,
                angle,
                IntraMiddleDirectionalAngleEdges::both(&left, &above),
                &mut out,
                st,
            )
            .unwrap();
            check_rows(&out, &want, w, h, st);
            if bd == BitDepth::Eight {
                let (l8, a8): (Vec<u8>, Vec<u8>) = (
                    left.iter().map(|&v| v as u8).collect(),
                    above.iter().map(|&v| v as u8).collect(),
                );
                let mut o8 = vec![0u8; st * h];
                predict_intra_middle_directional_angle_rect_into_with(
                    b,
                    bd,
                    sz,
                    angle,
                    IntraMiddleDirectionalAngleEdges::both(&l8, &a8),
                    &mut o8,
                    st,
                )
                .unwrap();
                check_rows(&o8, &want, w, h, st);
            }
            for mrl in [0usize, 2] {
                if mrl == 2 && (w > 16 || h > 16) {
                    continue;
                }
                let (il, ia) = (
                    fill_edge(h + mrl + 4, max, (kind + mrl) % 4, &mut seed),
                    fill_edge(w + mrl + 4, max, (kind + mrl + 1) % 4, &mut seed),
                );
                let want = middle_oracle(bd, sz, angle, &il, &ia, true, mrl);
                let mut out = vec![0u16; st * h];
                if mrl == 0 {
                    predict_intra_middle_directional_angle_rect_idif_into_with(
                        b,
                        bd,
                        sz,
                        angle,
                        IntraMiddleDirectionalAngleIdifEdges::both(&il, &ia),
                        &mut out,
                        st,
                    )
                    .unwrap();
                } else {
                    predict_intra_middle_directional_angle_rect_idif_mrl_into_with(
                        b,
                        bd,
                        sz,
                        angle,
                        IntraMiddleDirectionalAngleIdifMrlEdges::both(&il, &ia),
                        mrl,
                        &mut out,
                        st,
                    )
                    .unwrap();
                }
                check_rows(&out, &want, w, h, st);
            }
        }
    }
}

#[test]
fn directional_validation_and_edge_filter_invariants() {
    let b = crate::test_backend();
    for p in [0, 90, 91, 135, 180, 270] {
        assert!(IntraDirectionalAngle::try_from_p_angle(p).is_err());
    }
    for p in [89, 90, 180, 181] {
        assert!(IntraMiddleDirectionalAngle::try_from_p_angle(p).is_err());
    }
    let (s4, mut o8, mut o16) = (rect(2, 2), [0u8; 16], [0u16; 16]);
    let above = IntraDirectionalAngleEdges::above(&[1u8; 8]);
    for (bd, edges, len, st) in [
        (
            BitDepth::Eight,
            IntraDirectionalAngleEdges::left(&[1; 8]),
            16,
            4,
        ),
        (
            BitDepth::Eight,
            IntraDirectionalAngleEdges::above(&[1; 7]),
            16,
            4,
        ),
        (BitDepth::Ten, above, 16, 4),
        (BitDepth::Eight, above, 15, 4),
        (BitDepth::Eight, above, 16, 3),
    ] {
        assert!(
            predict_intra_directional_angle_rect_into_with(
                b,
                bd,
                s4,
                IntraDirectionalAngle::D45,
                edges,
                &mut o8[..len],
                st
            )
            .is_err()
        );
    }
    assert!(
        predict_intra_directional_angle_rect_into_with(
            b,
            BitDepth::Eight,
            s4,
            IntraDirectionalAngle::D45,
            IntraDirectionalAngleEdges::above(&[300u16; 8]),
            &mut o16,
            4
        )
        .is_err()
    );
    assert!(
        predict_intra_directional_angle_rect_one_sided_idif_into_with(
            b,
            BitDepth::Eight,
            s4,
            IntraDirectionalAngle::D203,
            IntraDirectionalAngleIdifEdges::above(&[1; 12]),
            &mut o8,
            4
        )
        .is_err()
    );
    assert!(
        predict_intra_middle_directional_angle_rect_into_with(
            b,
            BitDepth::Eight,
            s4,
            IntraMiddleDirectionalAngle::D135,
            IntraMiddleDirectionalAngleEdges::new(None, Some(&[1; 8])),
            &mut o8,
            4
        )
        .is_err()
    );
    assert!(
        predict_intra_middle_directional_angle_rect_into_with(
            b,
            BitDepth::Eight,
            s4,
            IntraMiddleDirectionalAngle::D135,
            IntraMiddleDirectionalAngleEdges::both(&[300u16; 8], &[1; 8]),
            &mut o16,
            4
        )
        .is_err()
    );
    assert!(
        predict_intra_middle_directional_angle_rect_idif_into_with(
            b,
            BitDepth::Eight,
            s4,
            IntraMiddleDirectionalAngle::D135,
            IntraMiddleDirectionalAngleIdifEdges::both(&[1u8; 4], &[1u8; 10]),
            &mut o8,
            4
        )
        .is_err()
    );

    assert_eq!(
        INTRA_EDGE_KERNEL,
        [[0, 4, 8, 4, 0], [0, 5, 6, 5, 0], [2, 4, 4, 4, 2]]
    );
    assert_eq!(
        filter_intra_edge_corner(10, 20, 30),
        ((10 * 5 + 20 * 6 + 30 * 5 + 8) >> 4) as u16
    );
    for sz in [0usize, 1, 2, 5, 16, 17, 33, 65] {
        for strength in 0..=3u8 {
            let src: Vec<u16> = (0..sz + 2).map(|i| ((i * 73 + 11) % 1024) as u16).collect();
            let (mut got, mut want) = (src.clone(), src.clone());
            apply_intra_edge_filter_with(b, &mut got, sz, strength).unwrap();
            if strength > 0 && sz >= 2 {
                let k = INTRA_EDGE_KERNEL[usize::from(strength - 1)];
                for i in 1..sz {
                    let s: i32 = (0..5)
                        .map(|j| {
                            k[j] * i32::from(
                                src[(i as isize + j as isize - 2).clamp(0, (sz - 1) as isize)
                                    as usize],
                            )
                        })
                        .sum();
                    want[i] = ((s + 8) >> 4) as u16;
                }
            }
            assert_eq!(got, want);
        }
    }
    let mut e = [1u8; 4];
    assert!(
        apply_intra_edge_filter_with(b, &mut e, 5, 1).is_err()
            && apply_intra_edge_filter_with(b, &mut e, 4, 4).is_err()
    );
}
