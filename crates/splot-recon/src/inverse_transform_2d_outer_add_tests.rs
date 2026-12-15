// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::dequant_process::{DequantBlockParams, dequantize_block};
use crate::inverse_transform_2d_8bit::{FlatDequant, InverseTransformAdd};
use crate::reconstruct_block::dequantize_with_secondary_and_backend as deq_sec;
use crate::{
    ReconSample, SecondaryInverseTransform, SecondaryQuant, coefficient_scan::TransformClass,
};

fn lcg(state: &mut u64, range: u32) -> i32 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*state >> 33) % u64::from(range)) as i32
}

fn copy_slice<T: Copy>(src: &[T]) -> Vec<T> {
    Vec::from(src)
}

fn check_fused<T: ReconSample + PartialEq + core::fmt::Debug>(
    tbl: InverseTransformAdd,
    inputs: [(&[i32], Option<FlatDequant>); 2],
    (bd, st): (BitDepth, usize),
    (pred, blk, exp): (&[T], &[T], &[T]),
) {
    let (be, mut scr, bw) = (
        crate::test_backend(),
        [[i32::MAX; 1024]; 2],
        blk.len() / (pred.len() / st),
    );
    let exact = pred.len() - st + bw;
    for (coeffs, fl) in inputs {
        let mut dst = copy_slice(pred);
        assert!(tbl.add_with(be, coeffs, (fl, bd), &mut dst, st, &mut scr) && dst == *exp);
        let mut dst = copy_slice(&pred[..exact]);
        assert!(tbl.add_with(be, coeffs, (fl, bd), &mut dst, st, &mut scr) && dst == exp[..exact]);
        let mut dst = vec![T::default(); pred.len()];
        assert!(tbl.add_onto_with(be, blk, coeffs, (fl, bd), &mut dst, st, &mut scr));
        assert!(
            dst.chunks(st)
                .zip(exp.chunks(st))
                .all(|(got, wv)| got[..bw] == wv[..bw])
        );
    }
    if bd == BitDepth::Ten {
        let mut hi = copy_slice(blk);
        if let Some(last) = hi.last_mut() {
            *last = T::try_from_u16(1024).unwrap();
        }
        let mut dst = copy_slice(pred);
        assert!(
            !tbl.add_onto_with(
                be,
                &hi,
                inputs[0].0,
                (inputs[0].1, bd),
                &mut dst,
                st,
                &mut scr
            ) && dst == *pred
        );
    }
}

fn check_sec<T: ReconSample + PartialEq + core::fmt::Debug>(bd: BitDepth) {
    let (mut rng, max, be, sel) = (
        11u64,
        u32::from(bd.max_sample()),
        crate::test_backend(),
        crate::KernelSelection::default(),
    );
    for (lw, lh, tx) in [(4, 2, 0), (4, 4, 0), (5, 5, 0), (4, 3, 5), (3, 4, 5)] {
        let (bw, bh) = (1usize << lw, 1usize << lh);
        let (tbl, st) = (InverseTransformAdd::new(tx, lw, lh, false).unwrap(), bw + 5);
        let dq = DequantBlockParams {
            dc_quant: 24,
            ac_quant: 36,
            tx_width: bw,
            tx_height: bh,
            dq_denom: 2,
            bit_depth: bd,
            qm: None,
        };
        for tr in [false, true] {
            let sec = SecondaryInverseTransform {
                w: bw,
                h: bh,
                n: if bh >= 8 { 16 } else { 8 },
                kernel: 0,
                sec_tx_type: 1,
                primary_scan_class: TransformClass::TwoD,
                transpose: tr,
                bit_depth: bd,
            };
            let quant: Vec<i32> = (0..=bw * bh / 2)
                .map(|_| lcg(&mut rng, 400) - 200)
                .collect();
            let pred: Vec<T> = (0..st * bh)
                .map(|_| T::try_from_u16(lcg(&mut rng, max + 1) as u16).unwrap())
                .collect();
            let (mut deq, mut scr) = (vec![0; bw * bh], [[i32::MAX; 1024]; 2]);
            let coded = deq_sec(be, sel, &dq, &quant, Some(&sec), &mut deq).unwrap();
            let (mut exp, mut dst) = (copy_slice(&pred), pred);
            assert!(tbl.add_with(be, &deq[..coded], (None, bd), &mut exp, st, &mut scr));
            let ok = tbl
                .add_secondary_quant_with(
                    be,
                    sel,
                    ((24, 36, 2), &sec),
                    SecondaryQuant::Raster(&quant),
                    &mut deq,
                    (&mut dst, st),
                    &mut scr,
                )
                .unwrap();
            assert!(ok && dst == exp);
        }
    }
}

#[test]
fn fused_deep_and_secondary_add_match_residual_path() {
    let mut rng = 7u64;
    let shapes = [
        (2, 2, 0, false),
        (2, 3, 3, false),
        (3, 2, 6, true),
        (3, 3, 9, false),
        (4, 3, 2, false),
        (4, 3, 0, false),
        (4, 5, 0, false),
        (5, 3, 0, false),
        (4, 4, 0, false),
        (5, 4, 0, false),
        (5, 5, 0, false),
        (3, 4, 15, true),
    ];
    for (lw, lh, tx, ddt) in shapes {
        let (bw, bh, st) = (1usize << lw, 1usize << lh, (1usize << lw) + 3);
        for (bd, wide) in [
            (BitDepth::Eight, false),
            (BitDepth::Eight, true),
            (BitDepth::Ten, true),
        ] {
            let Ok(prm) = InverseTransform2dOuter::resolve(tx, lw, lh, ddt, false, bd, None) else {
                continue;
            };
            let (tbl, max) = (
                InverseTransformAdd::new(tx, lw, lh, ddt).unwrap(),
                i32::from(bd.max_sample()),
            );
            for pat in 0..8 {
                let len = match pat {
                    0 => 1,
                    1 => 1 + bw,
                    7 => bw,
                    _ => bw * bh,
                };
                let ext = [i32::MIN, i32::MAX, -65_536, 65_535, 1 << 20, -(1 << 23)];
                let quant: Vec<i32> = (0..len)
                    .map(|i| match pat {
                        0 => 0,
                        1 => 400,
                        2 => 400 * i32::from(i % 2 == 1),
                        4 => ext[i % ext.len()],
                        5 if i / bw >= 4 && i / bw != 6 && i / bw != bh / 2 => 0,
                        6 => i32::from(i / bw == 5) * 400,
                        _ => lcg(&mut rng, 800) - 400,
                    })
                    .collect();
                let dq = DequantBlockParams {
                    dc_quant: 4 + lcg(&mut rng, 900) as u32,
                    ac_quant: 4 + lcg(&mut rng, 900) as u32,
                    tx_width: bw,
                    tx_height: bh,
                    dq_denom: 1 << lcg(&mut rng, 2),
                    bit_depth: bd,
                    qm: None,
                };
                let pred: Vec<u16> = (0..st * bh)
                    .map(|i| match pat {
                        0 => 0,
                        1 => max as u16,
                        2 => max as u16 * u16::from(i % 2 == 1),
                        _ => lcg(&mut rng, max as u32 + 1) as u16,
                    })
                    .collect();
                let (mut deq, mut res) = (vec![0; bw * bh], vec![0; bw * bh]);
                let coded = dequantize_block(&dq, &quant, &mut deq).unwrap();
                inverse_transform_2d_outer(&prm, &deq[..coded], &mut res).unwrap();
                let mut exp = copy_slice(&pred);
                for (row, rrow) in res.chunks_exact(bw).enumerate() {
                    for (dst, &rv) in exp[row * st..].iter_mut().zip(rrow) {
                        *dst = (i32::from(*dst) + rv).clamp(0, max) as u16;
                    }
                }
                let flat = FlatDequant::new(dq.dc_quant, dq.ac_quant, dq.dq_denom);
                if let Some(fv) = tbl.flat_residual(&quant, flat, bd) {
                    assert!(res.iter().all(|&rv| rv == fv));
                }
                let blk: Vec<u16> = (0..bw * bh).map(|i| pred[i / bw * st + i % bw]).collect();
                let inp = [(quant.as_slice(), flat), (&deq[..coded], None)];
                if wide {
                    check_fused(tbl, inp, (bd, st), (&pred, &blk, &exp));
                } else {
                    let nar = |sv: &[u16]| sv.iter().map(|&v| v as u8).collect::<Vec<_>>();
                    check_fused(tbl, inp, (bd, st), (&nar(&pred), &nar(&blk), &nar(&exp)));
                }
            }
        }
    }
    check_sec::<u8>(BitDepth::Eight);
    check_sec::<u16>(BitDepth::Ten);
}
