// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::ReconSample;
use crate::dequant_process::{DequantBlockParams, dequantize_block};
use crate::inverse_transform_2d_8bit::{FlatDequant, InverseTransformAdd};

struct Lcg(u64);

impl Lcg {
    fn next(&mut self, range: u32) -> i32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % u64::from(range)) as i32
    }
}

fn check_fused<T: ReconSample + PartialEq + core::fmt::Debug>(
    table: InverseTransformAdd,
    inputs: [(&[i32], Option<FlatDequant>); 2],
    (bd, stride): (BitDepth, usize),
    (pred, block, expected): (&[T], &[T], &[T]),
    label: &str,
) {
    let mut scratch = [[i32::MAX; 32 * 32]; 2];
    let w = block.len() / (pred.len() / stride);
    let exact = pred.len() - stride + w;
    for (coeffs, flat) in inputs {
        let mut dst = pred.to_vec(); // splot-copy-ok: test destination copy
        assert!(table.add_with(
            crate::test_backend(),
            coeffs,
            (flat, bd),
            &mut dst,
            stride,
            &mut scratch
        ));
        assert_eq!(dst, *expected, "{label} add");
        let mut dst = pred[..exact].to_vec(); // splot-copy-ok: test destination copy
        assert!(table.add_with(
            crate::test_backend(),
            coeffs,
            (flat, bd),
            &mut dst,
            stride,
            &mut scratch
        ));
        assert_eq!(dst, expected[..exact], "{label} add end");
        let mut dst = vec![T::default(); pred.len()];
        assert!(table.add_onto_with(
            crate::test_backend(),
            block,
            coeffs,
            (flat, bd),
            &mut dst,
            stride,
            &mut scratch
        ));
        for (r, want) in expected.chunks(stride).enumerate() {
            assert_eq!(
                dst[r * stride..][..w],
                want[..w],
                "{label} add_onto row {r}"
            );
        }
    }
    if bd == BitDepth::Ten {
        let mut high = block.to_vec(); // splot-copy-ok: test destination copy
        if let Some(s) = high.last_mut() {
            *s = T::try_from_u16(1024).unwrap();
        }
        let mut dst = pred.to_vec(); // splot-copy-ok: test destination copy
        let (coeffs, flat) = inputs[0];
        assert!(!table.add_onto_with(
            crate::test_backend(),
            &high,
            coeffs,
            (flat, bd),
            &mut dst,
            stride,
            &mut scratch
        ));
        assert_eq!(dst, *pred, "{label} rejected prediction");
    }
}

#[expect(clippy::too_many_arguments)]
fn run_case(
    p: &InverseTransform2dOuter,
    dq: &DequantBlockParams,
    quant: &[i32],
    pred: &[u16],
    stride: usize,
    wide: bool,
    table: InverseTransformAdd,
    label: &str,
) {
    let (w, h, max) = (
        dq.tx_width,
        dq.tx_height,
        i32::from(dq.bit_depth.max_sample()),
    );
    let (mut dequant, mut residual) = (vec![0; w * h], vec![0; w * h]);
    let coded = dequantize_block(dq, quant, &mut dequant).unwrap();
    inverse_transform_2d_outer(p, &dequant[..coded], &mut residual).unwrap();
    let mut expected = pred.to_vec(); // splot-copy-ok: test oracle copy
    for (r, res) in residual.chunks_exact(w).enumerate() {
        for (out, &rv) in expected[r * stride..].iter_mut().zip(res) {
            *out = (i32::from(*out) + rv).clamp(0, max) as u16;
        }
    }
    let flat = FlatDequant::new(dq.dc_quant, dq.ac_quant, dq.dq_denom);
    if let Some(v) = table.flat_residual(quant, flat, dq.bit_depth) {
        assert!(residual.iter().all(|&r| r == v));
    }
    let block: Vec<u16> = (0..w * h).map(|i| pred[i / w * stride + i % w]).collect();
    let inputs = [(quant, flat), (&dequant[..coded], None)];
    if wide {
        check_fused(
            table,
            inputs,
            (dq.bit_depth, stride),
            (pred, &block, &expected),
            label,
        );
    } else {
        let narrow = |s: &[u16]| s.iter().map(|&v| v as u8).collect::<Vec<_>>();
        check_fused(
            table,
            inputs,
            (dq.bit_depth, stride),
            (&narrow(pred), &narrow(&block), &narrow(&expected)),
            label,
        );
    }
}

#[test]
fn fused_and_deep_add_match_residual_path() {
    let mut rng = Lcg(7);
    let depths = [
        (BitDepth::Eight, false),
        (BitDepth::Eight, true),
        (BitDepth::Ten, true),
    ];
    for i in 0..4 * 4 * 16 * 2 {
        let (lw, lh, tx, ddt) = (
            2 + i / 128,
            2 + i / 32 % 4,
            (i / 2 % 16) as usize,
            i % 2 == 1,
        );
        let (w, h) = (1usize << lw, 1usize << lh);
        for (bd, wide) in depths {
            let Ok(p) = InverseTransform2dOuter::resolve(tx, lw, lh, ddt, false, bd, None) else {
                continue;
            };
            let table = InverseTransformAdd::new(tx, lw, lh, ddt).unwrap();
            let max = i32::from(bd.max_sample());
            for trial in 0..6 {
                let len = match trial {
                    0 => 1,
                    1 => 1 + rng.next(w as u32) as usize,
                    _ => 1 + rng.next((w * h) as u32) as usize,
                };
                let spread = if trial % 2 == 0 { 9 } else { 400 };
                let extreme = [i32::MIN, i32::MAX, -65_536, 65_535, 1 << 20, -(1 << 23)];
                let mut quant: Vec<i32> = (0..len)
                    .map(|_| {
                        if trial == 5 && rng.next(2) == 0 {
                            extreme[rng.next(extreme.len() as u32) as usize]
                        } else if rng.next(3) == 0 {
                            rng.next(2 * spread) - spread as i32
                        } else {
                            0
                        }
                    })
                    .collect();
                if let Some(last) = quant.last_mut() {
                    *last = 1 + rng.next(spread);
                }
                let dq = DequantBlockParams {
                    dc_quant: 4 + rng.next(900) as u32,
                    ac_quant: 4 + rng.next(900) as u32,
                    tx_width: w,
                    tx_height: h,
                    dq_denom: 1 << rng.next(2),
                    bit_depth: bd,
                    qm: None,
                };
                let stride = w + 3;
                let pred: Vec<u16> = (0..stride * h)
                    .map(|_| match rng.next(5) {
                        0 => 0,
                        1 => max as u16,
                        _ => rng.next(max as u32 + 1) as u16,
                    })
                    .collect();
                run_case(&p, &dq, &quant, &pred, stride, wide, table, "fused");
            }
            if !ddt && bd == BitDepth::Ten {
                let stride = w + 1;
                let pred: Vec<u16> = (0..stride * h).map(|at| (at * 37 % 1024) as u16).collect();
                let dq = DequantBlockParams {
                    dc_quant: 12,
                    ac_quant: 8,
                    tx_width: w,
                    tx_height: h,
                    dq_denom: 1,
                    bit_depth: bd,
                    qm: None,
                };
                // `|q| * quant >= 2^24` wraps in the § 7.14.4 product: `(1 << 22) + 1` and `i32::MIN` dequantize to small values.
                let wrapping = [(1 << 22) + 1, i32::MAX, i32::MIN];
                for (mag, quiet) in [3, 900, 8191, 32_767, 32_768, 131_071]
                    .into_iter()
                    .chain(wrapping)
                    .flat_map(|m| [(m, 0), (m, 2 * w)])
                {
                    let quant: Vec<i32> = (0..w * h.min(3))
                        .map(|at| {
                            let m = if at < quiet { 3 } else { mag };
                            if at % 3 == 2 { m.wrapping_neg() } else { m }
                        })
                        .collect();
                    run_case(&p, &dq, &quant, &pred, stride, true, table, "deep");
                }
            }
        }
    }
}

#[test]
fn secondary_add_matches_dequantized_prefix() {
    fn check<T: ReconSample + PartialEq + core::fmt::Debug>(bd: BitDepth) {
        use crate::SecondaryInverseTransform;
        use crate::coefficient_scan::TransformClass;
        use crate::reconstruct_block::dequantize_with_secondary_and_backend;
        let (mut rng, max) = (Lcg(11), u32::from(bd.max_sample()));
        for (lw, lh, tx) in [
            (4, 2, 0),
            (4, 3, 0),
            (4, 4, 0),
            (4, 5, 0),
            (5, 3, 0),
            (5, 4, 0),
            (5, 5, 0),
            (4, 4, 5),
            (4, 3, 5),
            (5, 2, 0),
            (3, 3, 0),
            (3, 4, 5),
        ] {
            let (w, h, large) = (1usize << lw, 1usize << lh, (1usize << lh) >= 8);
            let table = InverseTransformAdd::new(tx, lw, lh, false).unwrap();
            let stride = w + 5;
            for trial in 0..24 {
                let sec = SecondaryInverseTransform {
                    w,
                    h,
                    n: 1 + rng.next(if large { 32 } else { 8 }) as usize,
                    kernel: rng.next(if large { 11 } else { 14 }) as usize,
                    sec_tx_type: 1 + rng.next(3) as usize,
                    primary_scan_class: TransformClass::TwoD,
                    transpose: trial % 2 == 1,
                    bit_depth: bd,
                };
                let spread = if trial % 3 == 0 { 2000 } else { 40 };
                let quant: Vec<i32> = (0..=(rng.next((w * h) as u32) as usize))
                    .map(|_| rng.next(2 * spread) - spread as i32)
                    .collect();
                let dq = DequantBlockParams {
                    dc_quant: 4 + rng.next(900) as u32,
                    ac_quant: 4 + rng.next(900) as u32,
                    tx_width: w,
                    tx_height: h,
                    dq_denom: 1 << rng.next(2),
                    bit_depth: bd,
                    qm: None,
                };
                let pred: Vec<T> = (0..stride * h)
                    .map(|_| T::try_from_u16(rng.next(max + 1) as u16).unwrap())
                    .collect();
                let (mut dequant, mut scratch) = (vec![0; w * h], [[i32::MAX; 32 * 32]; 2]);
                let coded = dequantize_with_secondary_and_backend(
                    crate::test_backend(),
                    crate::KernelSelection::default(),
                    &dq,
                    &quant,
                    Some(&sec),
                    &mut dequant,
                )
                .unwrap();
                let (mut exp, mut dst) = (pred.clone(), pred);
                assert!(table.add_with(
                    crate::test_backend(),
                    &dequant[..coded],
                    (None, bd),
                    &mut exp,
                    stride,
                    &mut scratch
                ));
                assert!(
                    table
                        .add_secondary_with(
                            crate::test_backend(),
                            crate::KernelSelection::default(),
                            ((dq.dc_quant, dq.ac_quant, dq.dq_denom), &sec),
                            &quant,
                            &mut dequant,
                            (&mut dst, stride),
                            &mut scratch,
                        )
                        .unwrap()
                );
                assert_eq!(dst, exp);
            }
        }
    }
    check::<u8>(BitDepth::Eight);
    check::<u16>(BitDepth::Ten);
}
