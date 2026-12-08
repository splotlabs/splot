// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::intra_dc_math::round2_u32;
use crate::math::round2_i32;

fn rect(lw: u8, lh: u8) -> IntraRectBlockSize {
    IntraRectBlockSize::new(lw, lh).unwrap()
}

fn fill_edge(len: usize, max: u16, kind: usize, seed: &mut u64) -> Vec<u16> {
    (0..len)
        .map(|i| match kind {
            0 => 0,
            1 => max,
            2 => {
                if i & 1 == 0 {
                    0
                } else {
                    max
                }
            }
            _ => {
                *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                ((*seed >> 32) as u16) % (max + 1)
            }
        })
        .collect()
}

fn bilinear<T: ReconSample>(a: T, b: T, shift: u16) -> u16 {
    let w =
        u32::from(a.to_u16()) * u32::from(32 - shift) + u32::from(b.to_u16()) * u32::from(shift);
    round2_u32(w, 5) as u16
}

fn idif_tap<T: ReconSample>(
    edge: &[T],
    base: i32,
    shift: u16,
    bit_depth: BitDepth,
    edge_shift: i32,
) -> u16 {
    if shift == 0 {
        let off = logical_edge_offset(base, edge_shift, edge.len()).unwrap();
        return edge[off].to_u16();
    }
    let off = logical_edge_offset(base - 1, edge_shift, edge.len()).unwrap();
    let sum: i32 = DR_INTERP_FILTER[usize::from(shift)]
        .iter()
        .zip(&edge[off..off + 4])
        .map(|(&t, s)| t * i32::from(s.to_u16()))
        .sum();
    round2_i32(sum, 7).clamp(0, i32::from(bit_depth.max_sample())) as u16
}

fn one_sided_oracle<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edge: &[T],
    idif: bool,
    mrl: usize,
) -> Vec<u16> {
    let (w, h) = (size.width(), size.height());
    let max_base = if idif { w + h - 1 + 2 * mrl } else { w + h - 1 };
    let mut out = vec![0u16; w * h];
    for r in 0..h {
        for c in 0..w {
            let (idx, along) = match angle.branch() {
                DirectionalAngleBranch::Above { derivative } => {
                    ((r + 1 + mrl) * usize::from(derivative), c)
                }
                DirectionalAngleBranch::Left { derivative } => {
                    ((c + 1 + mrl) * usize::from(derivative), r)
                }
            };
            let base = (idx >> 6) + along;
            let shift = ((idx >> 1) & 0x1f) as u16;
            out[r * w + c] = if idif {
                let b = (base.min(max_base)) as i32;
                let s = if base > max_base { 0 } else { shift };
                idif_tap(edge, b, s, bit_depth, 2)
            } else if base < max_base {
                bilinear(edge[base], edge[base + 1], shift)
            } else {
                edge[max_base].to_u16()
            };
        }
    }
    out
}

fn middle_oracle<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    left: &[T],
    above: &[T],
    idif: bool,
    mrl: usize,
) -> Vec<u16> {
    let (w, h) = (size.width(), size.height());
    let b = angle.branch();
    let mrl_i = mrl as i32;
    let mut out = vec![0u16; w * h];
    for r in 0..h {
        for c in 0..w {
            let above_idx = (c as i32) * 64 - ((r as i32) + 1 + mrl_i) * i32::from(b.dx);
            let above_base = above_idx >> 6;
            let (edge, base, shift) = if above_base >= -1 - mrl_i {
                (above, above_base, directional_shift(above_idx))
            } else {
                let left_idx = (r as i32) * 64 - ((c as i32) + 1 + mrl_i) * i32::from(b.dy);
                (left, left_idx >> 6, directional_shift(left_idx))
            };
            out[r * w + c] = if idif {
                idif_tap(edge, base, shift, bit_depth, 2 + mrl_i)
            } else {
                let o0 = logical_edge_offset(base, 1, edge.len()).unwrap();
                let o1 = logical_edge_offset(base + 1, 1, edge.len()).unwrap();
                bilinear(edge[o0], edge[o1], shift)
            };
        }
    }
    out
}

#[test]
fn one_sided_bilinear_and_idif_match_oracle() {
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
    let angles: Vec<_> = (3..90)
        .chain(181..=267)
        .filter_map(|p| IntraDirectionalAngle::try_from_p_angle(p).ok())
        .collect();
    for (ai, &angle) in angles.iter().enumerate() {
        let (lw, lh) = shapes[ai % shapes.len()];
        let size = rect(lw, lh);
        let (w, h) = (size.width(), size.height());
        let stride = w + 3;
        let kind = ai % 4;
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let max = bd.max_sample();
            let edge = fill_edge(w + h, max, kind, &mut seed);
            let want = one_sided_oracle(bd, size, angle, &edge, false, 0);
            let mut out = vec![0u16; stride * h];
            let edges = if angle.uses_above_edge() {
                IntraDirectionalAngleEdges::above(&edge)
            } else {
                IntraDirectionalAngleEdges::left(&edge)
            };
            predict_intra_directional_angle_rect_into(bd, size, angle, edges, &mut out, stride)
                .unwrap();
            for r in 0..h {
                assert_eq!(&out[r * stride..r * stride + w], &want[r * w..(r + 1) * w]);
            }
            if bd == BitDepth::Eight {
                let e8: Vec<u8> = edge.iter().map(|&v| v as u8).collect();
                let mut o8 = vec![0u8; stride * h];
                let edges8 = if angle.uses_above_edge() {
                    IntraDirectionalAngleEdges::above(&e8)
                } else {
                    IntraDirectionalAngleEdges::left(&e8)
                };
                predict_intra_directional_angle_rect_into(bd, size, angle, edges8, &mut o8, stride)
                    .unwrap();
                for r in 0..h {
                    let row: Vec<u16> = o8[r * stride..r * stride + w]
                        .iter()
                        .map(|&v| u16::from(v))
                        .collect();
                    assert_eq!(row, want[r * w..(r + 1) * w]);
                }
            }
            for mrl in [0usize, 2] {
                if mrl == 2 && (w > 16 || h > 16) {
                    continue;
                }
                let idif_len = w + h + 4 + 2 * mrl;
                let iedge = fill_edge(idif_len, max, (kind + mrl) % 4, &mut seed);
                let want = one_sided_oracle(bd, size, angle, &iedge, true, mrl);
                let mut out = vec![0u16; stride * h];
                if mrl == 0 {
                    let ie = if angle.uses_above_edge() {
                        IntraDirectionalAngleIdifEdges::above(&iedge)
                    } else {
                        IntraDirectionalAngleIdifEdges::left(&iedge)
                    };
                    predict_intra_directional_angle_rect_one_sided_idif_into(
                        bd, size, angle, ie, &mut out, stride,
                    )
                    .unwrap();
                } else {
                    let ie = if angle.uses_above_edge() {
                        IntraDirectionalAngleIdifEdges::above(&iedge)
                    } else {
                        IntraDirectionalAngleIdifEdges::left(&iedge)
                    };
                    predict_intra_directional_angle_rect_one_sided_idif_mrl_into(
                        bd, size, angle, ie, mrl, &mut out, stride,
                    )
                    .unwrap();
                }
                for r in 0..h {
                    assert_eq!(&out[r * stride..r * stride + w], &want[r * w..(r + 1) * w]);
                }
            }
        }
    }
}

#[test]
fn middle_bilinear_and_idif_match_oracle() {
    let mut seed = 0x517c_c1b7_2722_0a95u64;
    let shapes = [
        (2, 2),
        (2, 3),
        (3, 2),
        (3, 3),
        (2, 4),
        (4, 2),
        (4, 4),
        (5, 4),
    ];
    let angles: Vec<_> = (91..180)
        .filter_map(|p| IntraMiddleDirectionalAngle::try_from_p_angle(p).ok())
        .collect();
    for (ai, &angle) in angles.iter().enumerate() {
        let (lw, lh) = shapes[ai % shapes.len()];
        let size = rect(lw, lh);
        let (w, h) = (size.width(), size.height());
        let stride = w + 3;
        let kind = ai % 4;
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let max = bd.max_sample();
            let left = fill_edge(h + 1, max, kind, &mut seed);
            let above = fill_edge(w + 1, max, (kind + 1) % 4, &mut seed);
            let want = middle_oracle(bd, size, angle, &left, &above, false, 0);
            let mut out = vec![0u16; stride * h];
            predict_intra_middle_directional_angle_rect_into(
                bd,
                size,
                angle,
                IntraMiddleDirectionalAngleEdges::both(&left, &above),
                &mut out,
                stride,
            )
            .unwrap();
            for r in 0..h {
                assert_eq!(&out[r * stride..r * stride + w], &want[r * w..(r + 1) * w]);
            }
            if bd == BitDepth::Eight {
                let l8: Vec<u8> = left.iter().map(|&v| v as u8).collect();
                let a8: Vec<u8> = above.iter().map(|&v| v as u8).collect();
                let mut o8 = vec![0u8; stride * h];
                predict_intra_middle_directional_angle_rect_into(
                    bd,
                    size,
                    angle,
                    IntraMiddleDirectionalAngleEdges::both(&l8, &a8),
                    &mut o8,
                    stride,
                )
                .unwrap();
                for r in 0..h {
                    let row: Vec<u16> = o8[r * stride..r * stride + w]
                        .iter()
                        .map(|&v| u16::from(v))
                        .collect();
                    assert_eq!(row, want[r * w..(r + 1) * w]);
                }
            }
            for mrl in [0usize, 2] {
                if mrl == 2 && (w > 16 || h > 16) {
                    continue;
                }
                let ileft = fill_edge(h + mrl + 4, max, (kind + mrl) % 4, &mut seed);
                let iabove = fill_edge(w + mrl + 4, max, (kind + mrl + 1) % 4, &mut seed);
                let want = middle_oracle(bd, size, angle, &ileft, &iabove, true, mrl);
                let mut out = vec![0u16; stride * h];
                if mrl == 0 {
                    predict_intra_middle_directional_angle_rect_idif_into_with(
                        crate::test_backend(),
                        bd,
                        size,
                        angle,
                        IntraMiddleDirectionalAngleIdifEdges::both(&ileft, &iabove),
                        &mut out,
                        stride,
                    )
                    .unwrap();
                } else {
                    predict_intra_middle_directional_angle_rect_idif_mrl_into_with(
                        crate::test_backend(),
                        bd,
                        size,
                        angle,
                        IntraMiddleDirectionalAngleIdifMrlEdges::both(&ileft, &iabove),
                        mrl,
                        &mut out,
                        stride,
                    )
                    .unwrap();
                }
                for r in 0..h {
                    assert_eq!(&out[r * stride..r * stride + w], &want[r * w..(r + 1) * w]);
                }
            }
        }
    }
}

#[test]
fn directional_validation_and_edge_filter_invariants() {
    for p in [0, 90, 91, 135, 180, 270] {
        assert!(IntraDirectionalAngle::try_from_p_angle(p).is_err());
    }
    for p in [89, 90, 180, 181] {
        assert!(IntraMiddleDirectionalAngle::try_from_p_angle(p).is_err());
    }
    let s4 = rect(2, 2);
    let mut o8 = [0u8; 16];
    let mut o16 = [0u16; 16];
    assert!(
        predict_intra_directional_angle_rect_into(
            BitDepth::Eight,
            s4,
            IntraDirectionalAngle::D45,
            IntraDirectionalAngleEdges::left(&[1; 8]),
            &mut o8,
            4
        )
        .is_err()
    );
    assert!(
        predict_intra_directional_angle_rect_into(
            BitDepth::Eight,
            s4,
            IntraDirectionalAngle::D45,
            IntraDirectionalAngleEdges::above(&[1; 7]),
            &mut o8,
            4
        )
        .is_err()
    );
    assert!(
        predict_intra_directional_angle_rect_into(
            BitDepth::Ten,
            s4,
            IntraDirectionalAngle::D45,
            IntraDirectionalAngleEdges::above(&[1u8; 8]),
            &mut o8,
            4
        )
        .is_err()
    );
    assert!(
        predict_intra_directional_angle_rect_into(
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
        predict_intra_directional_angle_rect_into(
            BitDepth::Eight,
            s4,
            IntraDirectionalAngle::D45,
            IntraDirectionalAngleEdges::above(&[1; 8]),
            &mut o8[..15],
            4
        )
        .is_err()
    );
    assert!(
        predict_intra_directional_angle_rect_into(
            BitDepth::Eight,
            s4,
            IntraDirectionalAngle::D45,
            IntraDirectionalAngleEdges::above(&[1; 8]),
            &mut o8,
            3
        )
        .is_err()
    );
    assert!(
        predict_intra_directional_angle_rect_one_sided_idif_into(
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
        predict_intra_middle_directional_angle_rect_into(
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
        predict_intra_middle_directional_angle_rect_into(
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
            crate::test_backend(),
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
            let mut got = src.clone();
            apply_intra_edge_filter(&mut got, sz, strength).unwrap();
            let mut want = src.clone();
            if strength > 0 && sz >= 2 {
                let k = INTRA_EDGE_KERNEL[usize::from(strength - 1)];
                for i in 1..sz {
                    let s: i32 = (0..5)
                        .map(|j| {
                            let idx =
                                (i as isize + j as isize - 2).clamp(0, (sz - 1) as isize) as usize;
                            k[j] * i32::from(src[idx])
                        })
                        .sum();
                    want[i] = ((s + 8) >> 4) as u16;
                }
            }
            assert_eq!(got, want, "sz {sz} strength {strength}");
        }
    }
    let mut e = [1u8; 4];
    assert!(apply_intra_edge_filter(&mut e, 5, 1).is_err());
    assert!(apply_intra_edge_filter(&mut e, 4, 4).is_err());
}
