// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::dequant_process::{DequantBlockParams, dequantize_block};
use crate::inverse_transform_2d_8bit::{FlatDequant, InverseTransformAdd};
use crate::reconstruct_block::dequantize_with_secondary_and_backend as deq_sec;
use crate::transform_reference::{add_samples, reference_transform_2d};
use crate::{
    ReconSample, SecondaryInverseTransform, SecondaryQuant, coefficient_scan::TransformClass,
};

fn check_fused<T: ReconSample + PartialEq + core::fmt::Debug>(
    tbl: &InverseTransformAdd,
    inputs: [(&[i32], Option<FlatDequant>); 2],
    (bd, st, bw): (BitDepth, usize, usize),
    (pred, exp): (&[T], &[T]),
) {
    let (be, mut scr) = (crate::test_backend(), [[i32::MAX; 1024]; 2]);
    for (coeffs, fl) in inputs {
        for len in [pred.len(), pred.len() - st + bw] {
            let mut dst = Vec::from(pred);
            dst.truncate(len);
            assert!(
                tbl.add_with(be, coeffs, (fl, bd), &mut dst, st, &mut scr) && dst == exp[..len]
            );
        }
    }
}

fn lcg(st: &mut u64, r: u32) -> i32 {
    (crate::lcg_next(st) % u64::from(r)) as i32
}

macro_rules! dqp {
    ($dc:expr, $ac:expr, $w:expr, $h:expr, $d:expr, $bd:expr) => {
        DequantBlockParams {
            dc_quant: $dc,
            ac_quant: $ac,
            tx_width: $w,
            tx_height: $h,
            dq_denom: $d,
            bit_depth: $bd,
            qm: None,
        }
    };
}

fn check_sec<T: ReconSample + PartialEq + core::fmt::Debug>(bd: BitDepth) {
    #[rustfmt::skip]
    const SEC: [(u32, u32, usize); 6] = [(4, 2, 0), (4, 4, 0), (5, 5, 0), (4, 3, 5), (3, 4, 5), (6, 5, 0)];
    let (mut rng, max, be) = (11u64, u32::from(bd.max_sample()), crate::test_backend());
    for (lw, lh, tx) in SEC {
        let (bw, bh) = (1usize << lw, 1usize << lh);
        let (aw, ah, st) = (bw.min(32), bh.min(32), bw + 5);
        let Some(tbl) = InverseTransformAdd::new(tx, lw, lh, false) else {
            continue;
        };
        let (dq, mut deq) = (dqp!(24, 36, aw, ah, 2, bd), vec![0; aw * ah]);
        for (transpose, limit) in [(false, 200), (true, 200), (false, 32768), (true, 32768)] {
            let sec = SecondaryInverseTransform {
                w: aw,
                h: ah,
                n: if ah >= 8 { 16 } else { 8 },
                kernel: 0,
                sec_tx_type: 1,
                primary_scan_class: TransformClass::TwoD,
                transpose,
                bit_depth: bd,
            };
            let q: Vec<_> = (0..=aw * ah / 2)
                .map(|_| lcg(&mut rng, 2 * limit) - limit as i32)
                .collect();
            let pred: Vec<T> = (0..st * bh)
                .map(|_| T::try_from_u16(lcg(&mut rng, max + 1) as u16).unwrap())
                .collect();
            let (mut exp, mut dst, mut scr) = (pred.clone(), pred, [[i32::MAX; 1024]; 2]);
            let coded = deq_sec(be, &dq, &q, Some(&sec), &mut deq).unwrap();
            if bd == BitDepth::Ten && limit > 200 {
                assert!(deq[..coded].iter().any(|c| c.unsigned_abs() > 32767));
            }
            assert!(tbl.add_with(be, &deq[..coded], (None, bd), &mut exp, st, &mut scr));
            let r = tbl.add_secondary_quant_with(
                be,
                ((24, 36, 2), &sec),
                SecondaryQuant::Raster(&q),
                &mut deq,
                (&mut dst, st),
                &mut scr,
            );
            assert!(r.unwrap() && dst == exp);
        }
    }
}

fn check_outer_shapes(
    shapes: &[(u32, u32, usize, bool)],
    mut rng: u64,
    pats: &[usize],
    cref: bool,
) {
    let ext = [i32::MIN, i32::MAX, -65_536, 65_535, 1 << 20, -(1 << 23)];
    let nar = |sv: &[u16]| sv.iter().map(|&v| v as u8).collect::<Vec<_>>();
    for &(lw, lh, tx, ddt) in shapes {
        let (bw, bh) = (1usize << lw, 1usize << lh);
        let (aw, ah, st) = (bw.min(32), bh.min(32), bw + 3);
        let Some(tbl) = InverseTransformAdd::new(tx, lw, lh, ddt) else {
            continue;
        };
        for (bd, wide) in [
            (BitDepth::Eight, false),
            (BitDepth::Eight, true),
            (BitDepth::Ten, true),
        ] {
            let Ok(prm) = InverseTransform2dOuter::resolve(tx, lw, lh, ddt, false, bd, None) else {
                continue;
            };
            let max = i32::from(bd.max_sample());
            for &pat in pats {
                let len = match pat {
                    0 => 1,
                    1 => 1 + aw,
                    3 => (ah - 1) * aw,
                    7 | 10 => aw,
                    8 | 9 => 2 * aw,
                    _ => aw * ah,
                };
                let quant: Vec<i32> = (0..len)
                    .map(|i| match pat {
                        0 => 0,
                        1 => [300, 400][usize::from(cref)],
                        2 => 400 * i32::from(i % 2 == 1),
                        4 | 8 => ext[i % ext.len()],
                        5 if cref && i / aw >= 4 && i / aw != 6 && i / aw != ah / 2 => 0,
                        6 if cref => i32::from(i / aw == 5) * 400,
                        10 => i32::from(i == 0) * 400,
                        _ => lcg(&mut rng, 800) - 400,
                    })
                    .collect();
                let (dc, ac) = (4 + lcg(&mut rng, 900) as u32, 4 + lcg(&mut rng, 900) as u32);
                let den = 1 << lcg(&mut rng, 2 + u32::from(!cref));
                let dq = dqp!(dc, ac, aw, ah, den, bd);
                let pred: Vec<u16> = (0..st * bh)
                    .map(|i| match pat {
                        0 => 0,
                        1 => max as u16,
                        2 | 8 => max as u16 * u16::from(i % 2 == 1),
                        _ => lcg(&mut rng, max as u32 + 1) as u16,
                    })
                    .collect();
                let (mut deq, mut res) = (vec![0; aw * ah], vec![0; bw * bh]);
                let coded = dequantize_block(&dq, &quant, &mut deq).unwrap();
                inverse_transform_2d_outer(&prm, &deq[..coded], &mut res).unwrap();
                if cref {
                    let mut ref_res = vec![0; bw * bh];
                    reference_transform_2d(&prm.inner(), &deq[..coded], &mut ref_res);
                    assert_eq!(res, ref_res);
                }
                let mut exp = pred.clone();
                add_samples(&mut exp, (0, bw, st), bd.max_sample(), &res);
                let flat = FlatDequant::new(dq.dc_quant, dq.ac_quant, dq.dq_denom);
                let fl = tbl.flat_residual(&quant, flat, bd);
                assert!(fl.is_none_or(|v| res.iter().all(|&r| r == v)));
                let inp = [(quant.as_slice(), flat), (&deq[..coded], None)];
                if wide {
                    check_fused(tbl, inp, (bd, st, bw), (&pred, &exp));
                } else {
                    check_fused(tbl, inp, (bd, st, bw), (&nar(&pred), &nar(&exp)));
                }
            }
        }
    }
}

#[test]
fn fused_deep_and_secondary_add_match_residual_path() {
    #[rustfmt::skip]
    const SHAPES: [(u32, u32, usize, bool); 14] = [
        (2, 2, 0, false), (2, 3, 3, false), (3, 2, 6, true), (3, 3, 9, false), (3, 3, 0, false),
        (3, 4, 0, false), (4, 3, 2, false), (4, 3, 0, false), (4, 5, 0, false), (5, 3, 0, false),
        (4, 4, 0, false), (5, 4, 0, false), (5, 5, 0, false), (3, 4, 15, true),
    ];
    check_outer_shapes(&SHAPES, 7, &(0..11).collect::<Vec<_>>(), true);
    check_sec::<u8>(BitDepth::Eight);
    check_sec::<u16>(BitDepth::Ten);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn fused_64_side_add_matches_outer_residual_path() {
    #[rustfmt::skip]
    const SHAPES: [(u32, u32, usize, bool); 9] = [
        (2, 6, 0, false), (6, 2, 0, false), (4, 6, 0, false), (6, 4, 0, false),
        (5, 6, 0, false), (6, 5, 0, false), (6, 6, 0, false), (5, 6, 9, false), (6, 5, 9, false),
    ];
    check_outer_shapes(&SHAPES, 19, &[0, 1, 2, 4, 5, 7, 8, 10], false);
}
