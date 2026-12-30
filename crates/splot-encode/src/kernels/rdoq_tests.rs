// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::encoder_syntax::{
    IntraModes, IntraTileSyntax, Partition, TransformBlock, TxType, dct_recon_params,
};
use crate::headers::{
    EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
    build_encoder_sequence_header, build_key_frame_header,
};
use crate::rd::coeff_rate::{
    CdfCoeffRates, RateSink, RowCaches, block_rate as block_rate_of_writer,
};
use crate::test_support::refs_for;
use proptest::prelude::*;
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
use splot_recon::{BitDepth, PlaneId, dequant_coefficient, max_quantizer_index, quantizer_value};

use super::super::{EncoderKernels, ForwardTransform2d, Quantizer, ScalarKernels, SimdKernels};
use super::{
    ApproxCoeffRates, BASE_SYMBOLS, BR_SYMBOLS, CoeffRates, KernelError, LevelContext,
    QuantizedSpan, RdoqBlock, Walk, base_levels, hide_parity, level_grid, rdoq, rdoq_fsc,
};

/// One type of each class: 2D, identity, vertical and horizontal.
const TYPES: [TxType; 6] = [
    TxType::DctDct,
    TxType::FlipadstAdst,
    TxType::Idtx,
    TxType::VDct,
    TxType::HAdst,
    TxType::VFlipadst,
];

#[test]
fn raster_prefix_preserves_partial_groups() {
    let backend = crate::test_simd_backend();
    for n in (0..=96).chain([127, 128, 255, 256, 512, 1024]) {
        let mut levels = vec![0; n + 1];
        for i in 0..=n {
            levels[i] = if i % 2 == 0 { i32::MIN } else { i32::MAX };
            let prefix = &levels[..n];
            let end = if i < n { i + 1 } else { 0 };
            assert_eq!(super::raster_end(backend, prefix), end);
            assert_eq!(
                super::coded_len(backend, prefix, 1),
                end.next_multiple_of(32).min(n)
            );
            assert_eq!(super::coded_len(backend, prefix, 0), 0);
            levels[i] = 0;
        }
    }
    let mut levels = [0; 160];
    for i in [3, 19, 34, 47, 53, 62, 70, 97] {
        levels[i] = if i % 2 == 0 { -7 } else { 5 };
    }
    for (n, end) in [
        (16, 4usize),
        (32, 20),
        (52, 48),
        (64, 63),
        (96, 71),
        (99, 98),
        (160, 98),
    ] {
        let prefix = &levels[..n];
        assert_eq!(super::raster_end(backend, prefix), end);
        assert_eq!(
            super::coded_len(backend, prefix, 8),
            end.next_multiple_of(32).min(n)
        );
    }
}

#[test]
fn syntax_end_matches_the_reverse_scan() {
    use crate::encoder_syntax::{Ist, block_eob, coefficient_scan};
    let backend = crate::test_simd_backend();
    for tx_size in 0..splot_core::tables::conversion::TX_WIDTH_LOG2.len() {
        for tx_type in TYPES {
            let tx = TransformBlock {
                tx_type,
                tx_size,
                x: 0,
                y: 0,
                plane: 1,
                fills_block: true,
                ist: Ist::OFF,
                cctx: 0,
            };
            let scan = coefficient_scan(&tx).unwrap();
            let n = scan.len();
            let mut levels = vec![0; n + 1];
            let check = |v: &[i32]| {
                let expected = scan
                    .iter()
                    .rposition(|&p| v.get(usize::from(p)).is_some_and(|&q| q != 0))
                    .map_or(0, |i| i + 1);
                assert_eq!(block_eob(backend, &tx, v).unwrap(), expected);
            };
            for i in 0..=n {
                levels[i] = if i % 2 == 0 { i32::MIN } else { i32::MAX };
                for prefix in [0, i, i + 1, n, n + 1] {
                    check(&levels[..prefix]);
                }
                levels[i] = 0;
            }
            if n <= 32 {
                for i in (0..n).step_by(2) {
                    levels[i] = 1;
                }
                for prefix in 0..=n {
                    check(&levels[..prefix]);
                }
            }
        }
    }
}

#[test]
fn raster_maximum_matches_each_scan_position() {
    let backend = crate::test_simd_backend();
    let mut block = small_block();
    for log2_width in 2..=5 {
        for log2_height in 2..=5 {
            block.log2_width = log2_width;
            block.log2_height = log2_height;
            let (width, height) = (1 << log2_width, 1 << log2_height);
            for tx_type in [TxType::DctDct, TxType::HAdst, TxType::VDct] {
                block.tx_type = tx_type;
                let scan = super::type_scan(width, height, tx_type).unwrap();
                let mut samples = vec![0; scan.len() + 1];
                let levels = &mut samples[1..];
                let end =
                    |v: &[i32], count| super::eob::end(backend, &block, scan, v, count).unwrap();
                let unknown = |v: &[i32]| {
                    super::scan_end(backend, (width, height), tx_type, scan, v).unwrap()
                };
                assert_eq!(end(levels, 0), 0);
                assert_eq!(unknown(levels), 0);
                assert_eq!(unknown(&[]), 0);
                for (rank, &pos) in scan.iter().enumerate() {
                    let i = usize::from(pos);
                    levels[i] = if rank % 2 == 0 { i32::MIN } else { i32::MAX };
                    assert_eq!(end(levels, 1), rank + 1);
                    assert_eq!(unknown(levels), rank + 1);
                    assert_eq!(unknown(&levels[..=i]), rank + 1);
                    assert_eq!(unknown(&levels[..i]), 0);
                    if rank != 0 {
                        levels[0] = -1;
                        assert_eq!(end(levels, 2), rank + 1);
                        levels[0] = 0;
                    }
                    levels[i] = 0;
                }
                for (i, &pos) in scan.iter().enumerate().step_by(2) {
                    levels[usize::from(pos)] = 1;
                    assert_eq!(end(levels, i / 2 + 1), i + 1);
                    assert_eq!(unknown(levels), i + 1);
                }
                samples.push(i32::MIN);
                assert_eq!(unknown(&samples[1..]), scan.len() - 1);
                let levels = &mut samples[1..=scan.len()];
                levels.fill(0);
                let mut dequant = vec![0; scan.len()];
                for cut in 0..scan.len() {
                    let end = (cut + 1 + cut % 37).min(scan.len());
                    for &p in &scan[..end] {
                        levels[usize::from(p)] = -17;
                        dequant[usize::from(p)] = 29;
                    }
                    super::eob::clear(backend, &block, scan, cut..end, levels, &mut dequant)
                        .unwrap();
                    for (rank, &p) in scan.iter().enumerate() {
                        let i = usize::from(p);
                        let expected = if rank < cut { (-17, 29) } else { (0, 0) };
                        assert_eq!((levels[i], dequant[i]), expected);
                    }
                }
            }
        }
    }
}

fn block() -> impl Strategy<Value = RdoqBlock<'static>> {
    (
        (any::<bool>(), 0u32..=1000, -64i32..=64),
        2u32..=5,
        2u32..=5,
        0usize..3,
        proptest::sample::select(&TYPES[..]),
    )
        .prop_map(
            |((ten, qindex, delta), log2_width, log2_height, plane, tx_type)| {
                let bit_depth = if ten { BitDepth::Ten } else { BitDepth::Eight };
                let qindex = qindex % (max_quantizer_index(bit_depth) + 1);
                RdoqBlock {
                    dc_q2: quantizer_value(qindex, delta, bit_depth),
                    ac_q2: quantizer_value(qindex, 0, bit_depth),
                    dq_denom: Quantizer::dq_denom_without_tcq(log2_width, log2_height),
                    bit_depth,
                    log2_width,
                    log2_height,
                    plane,
                    tx_type,
                    qm: None,
                }
            },
        )
}

fn coefficient() -> impl Strategy<Value = i32> {
    prop_oneof![
        6 => -64i32..=64,
        6 => -4096i32..=4096,
        1 => -(1i32 << 20)..=(1 << 20),
    ]
}

/// A block with its coefficients and a `lambda_q8`.
fn case() -> impl Strategy<Value = (RdoqBlock<'static>, Vec<i32>, u64)> {
    block().prop_flat_map(|b| {
        let n = 1usize << (b.log2_width + b.log2_height);
        (
            Just(b),
            proptest::collection::vec(coefficient(), n),
            prop_oneof![Just(0u64), 0u64..1 << 12, 0u64..1 << 40],
        )
    })
}

fn run(
    k: &impl EncoderKernels,
    b: &RdoqBlock<'_>,
    coeffs: &[i32],
    lambda: u64,
) -> (Vec<i32>, Vec<i32>, usize) {
    let mut levels = vec![0; coeffs.len()];
    let mut dequant = vec![0; coeffs.len()];
    let (eob, coded) = rdoq(
        (k, crate::test_simd_backend()),
        b,
        coeffs,
        &mut ApproxCoeffRates,
        lambda,
        &mut levels,
        &mut dequant,
    )
    .unwrap();
    if let Some((rate, error)) = coded {
        assert_eq!(rate.0, block_rate(b, &levels, &mut ApproxCoeffRates));
        let square = |v: i64| v * v;
        let moved =
            |(&c, &dq): (&i32, &i32)| square(i64::from(c) - i64::from(dq)) - square(c.into());
        assert_eq!(error, coeffs.iter().zip(&dequant).map(moved).sum::<i64>());
    }
    (levels, dequant, eob)
}

fn quantize(b: &RdoqBlock<'_>, rounding_q8: u32, coeffs: &[i32]) -> (Vec<i32>, Vec<i32>) {
    let q = Quantizer::new(b.dc_q2, b.ac_q2, b.dq_denom, b.bit_depth, rounding_q8).unwrap();
    let mut levels = vec![0; coeffs.len()];
    let mut dequant = vec![0; coeffs.len()];
    SimdKernels
        .quantize(
            crate::test_simd_backend(),
            &q,
            coeffs,
            &mut levels,
            &mut dequant,
        )
        .unwrap();
    (levels, dequant)
}

/// The rate of `levels` in the writer's coding order under `rates`.
fn block_rate(b: &RdoqBlock<'_>, levels: &[i32], rates: &mut impl CoeffRates) -> u64 {
    let mut grid = level_grid(b).unwrap();
    let mut walk = Walk::new(b, &mut grid);
    let scan = walk.scan;
    let eob = scan
        .iter()
        .rposition(|&pos| levels[usize::from(pos)] != 0)
        .map_or(0, |last| last + 1);
    let mut rate = u64::from(rates.eob(b, eob));
    for c in (0..eob).rev() {
        let pos = usize::from(scan[c]);
        let level = levels[pos].unsigned_abs();
        let costs = walk.costs(rates, c, c + 1 == eob, level, None);
        let (bits, next) = costs.rate(level, walk.hr_level_avg);
        rate += u64::from(bits);
        walk.commit(pos, level, &costs, next);
    }
    rate
}

/// Checks that every context [`rdoq`] passes matches the scan position.
struct CheckedRates {
    block: RdoqBlock<'static>,
    scan: &'static [u16],
}

impl CheckedRates {
    fn check(&self, ctx: &LevelContext<'_>) {
        let width = 1 << self.block.log2_width;
        assert_eq!(usize::from(self.scan[ctx.c]), ctx.row * width + ctx.col);
        assert_eq!(
            ctx.is_lf,
            ctx.levels
                .is_low_frequency(ctx.row, ctx.col, self.block.plane)
        );
        assert!(ctx.base_class <= 4 && ctx.br_class <= 6);
    }
}

impl CoeffRates for CheckedRates {
    fn eob(&mut self, block: &RdoqBlock<'_>, eob: usize) -> u32 {
        ApproxCoeffRates.eob(block, eob)
    }

    fn base(&mut self, ctx: &LevelContext<'_>) -> [u32; BASE_SYMBOLS] {
        self.check(ctx);
        ApproxCoeffRates.base(ctx)
    }

    fn br(&mut self, ctx: &LevelContext<'_>) -> [u32; BR_SYMBOLS] {
        self.check(ctx);
        ApproxCoeffRates.br(ctx)
    }

    fn sign(&mut self, ctx: &LevelContext<'_>) -> u32 {
        ApproxCoeffRates.sign(ctx)
    }
}

/// Reads the live facade rows a CDF-backed model uses, with the approximate costs.
struct FacadeRates {
    syntax: IntraTileSyntax,
    tx: TransformBlock,
}

impl CoeffRates for FacadeRates {
    fn eob(&mut self, block: &RdoqBlock<'_>, eob: usize) -> u32 {
        assert!(self.syntax.txb_skip_cdf(&self.tx, false).unwrap().len() >= 2);
        assert!(self.syntax.eob_pt_cdf(0, self.tx.tx_size).unwrap().len() >= 5);
        ApproxCoeffRates.eob(block, eob)
    }

    fn base(&mut self, ctx: &LevelContext<'_>) -> [u32; BASE_SYMBOLS] {
        let tx_size = self.tx.tx_size;
        let symbols = base_levels(ctx.is_lf) as usize + 2 - usize::from(ctx.is_last);
        let row = if ctx.is_last {
            let h = 4 << tx_size;
            self.syntax
                .coeff_base_eob_cdf(0, tx_size, ctx.c, (tx_size as u32 + 2, h), ctx.is_lf)
        } else {
            self.syntax
                .coeff_base_cdf(ctx.levels, 0, tx_size, (ctx.row, ctx.col, ctx.c), ctx.is_lf)
        };
        assert!(row.unwrap().len() >= symbols);
        ApproxCoeffRates.base(ctx)
    }

    fn br(&mut self, ctx: &LevelContext<'_>) -> [u32; BR_SYMBOLS] {
        let row = self
            .syntax
            .coeff_br_cdf(ctx.levels, 0, (ctx.row, ctx.col), ctx.is_lf);
        assert!(row.unwrap().len() >= BR_SYMBOLS);
        ApproxCoeffRates.br(ctx)
    }

    fn sign(&mut self, ctx: &LevelContext<'_>) -> u32 {
        let row = self
            .syntax
            .sign_cdf(&self.tx, ctx.levels, (ctx.row, ctx.col))
            .unwrap();
        assert!(row.is_none_or(|row| row.len() >= 2));
        ApproxCoeffRates.sign(ctx)
    }
}

/// The syntax of a 64x64 key frame with `tools`.
fn key_frame_syntax(tools: EncoderToolFlags) -> IntraTileSyntax {
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools,
    })
    .unwrap();
    let core = build_key_frame_header(
        &seq.clone(),
        90,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    IntraTileSyntax::new(&seq, &core, &refs_for(&seq), 0).unwrap()
}

#[test]
fn fsc_magnitudes_preserve_order_and_borders() {
    use super::fsc::{SIDE, magnitude_grid};
    use crate::encoder_syntax::FSC_MAX_LEVEL;

    let backend = crate::test_simd_backend();
    let extremes = [
        i32::MIN,
        i32::MAX,
        -32769,
        32768,
        -129,
        128,
        -127,
        127,
        -7,
        -6,
        -5,
        -1,
        0,
        1,
        5,
        6,
        7,
    ];
    for width in [4, 8, 16, 32] {
        for height in [4, 8, 16, 32] {
            for offset in 0..extremes.len() {
                let levels: Vec<_> = (0..width * height)
                    .map(|i| extremes[(i + offset) % extremes.len()])
                    .collect();
                let mut grid = [0xa5; SIDE * SIDE];
                let mut expected = grid;
                for (i, &level) in levels.iter().enumerate() {
                    let row = i / width + 1;
                    expected[row * (width + 1) + i % width + 1] =
                        i64::from(level).abs().min(i64::from(FSC_MAX_LEVEL)) as u8;
                }
                magnitude_grid(backend, width, &levels, &mut grid);
                assert_eq!(grid, expected, "{width}x{height}, offset {offset}");
            }
        }
    }
}

#[test]
fn fsc_rejects_partial_and_oversized_scans() {
    let block = RdoqBlock {
        tx_type: TxType::Idtx,
        ..small_block()
    };
    for n in [0, 15, 17] {
        assert!(
            rdoq_fsc(
                (&SimdKernels, crate::test_simd_backend()),
                &block,
                &[0; 17][..n],
                &super::FscCosts::default(),
                |_| 0,
                1,
                (&mut [0; 17][..n], &mut [0; 17][..n]),
            )
            .is_err()
        );
    }
}

/// The FSC rate is that of the writer, whether a level is dropped or not, and the chosen
/// levels cost less than the deadzone and the nearest ones.
#[test]
fn fsc_levels_cost_less_at_the_rate_of_the_writer() {
    let mut syntax = key_frame_syntax(EncoderToolFlags {
        fsc: true,
        ..EncoderToolFlags::default()
    });
    let mut node = syntax.superblock_root(0, 0);
    syntax.begin_superblock(node);
    let mut rng = Residuals(11);
    let (mut priced, mut dropped, mut empty) = (0, 0, 0);
    for log2 in (2..=5).rev() {
        for half in [Partition::Horz, Partition::Vert] {
            node = syntax.children(node, half).unwrap()[0];
        }
        let leaf = syntax.leaf(node).unwrap();
        let modes = IntraModes {
            fsc: true,
            ..IntraModes::DC
        };
        let tx = syntax.plan_leaf(&leaf, modes).unwrap()[0];
        assert!(syntax.uses_fsc(&tx), "side {}", 1 << log2);
        let b = RdoqBlock {
            dc_q2: 320,
            ac_q2: 320,
            dq_denom: Quantizer::dq_denom_without_tcq(log2, log2),
            log2_width: log2,
            log2_height: log2,
            tx_type: TxType::Idtx,
            ..small_block()
        };
        let step = 40 / b.dq_denom as i32;
        let lambda = (step as u64).pow(2) * 40;
        let mut totals = [0i128; 3];
        for case in 0..60 {
            let coeffs: Vec<i32> = (0..1 << (2 * log2))
                .map(|_| match rng.next(1 + case % 9) {
                    0 => rng.next(step * if case % 4 == 0 { 12 } else { 2 }),
                    _ => rng.next(step / 2),
                })
                .collect();
            let mut writer = |levels: &[i32]| {
                let mut sink = RateSink::frozen();
                block_rate_of_writer(&mut syntax, &mut sink, &tx, levels, false, None).unwrap()
            };
            let deadzone = quantize(&b, 96, &coeffs).0;
            let nearest = quantize(&b, 128, &coeffs).0;
            let plain = [&deadzone, &nearest].map(|levels| writer(levels));
            let mut rows = RowCaches::default();
            let (mut levels, mut dequant) = (vec![7; coeffs.len()], vec![0; coeffs.len()]);
            let (nonzero, coded) = {
                let mut rates = CdfCoeffRates::new(&mut syntax, &tx, &mut rows);
                let costs = rates.fsc().unwrap();
                rdoq_fsc(
                    (&SimdKernels, crate::test_simd_backend()),
                    &b,
                    &coeffs,
                    &costs,
                    |coded| rates.eob(&b, coded),
                    lambda,
                    (&mut levels, &mut dequant),
                )
                .unwrap()
            };
            assert_eq!(nonzero, levels.iter().filter(|&&level| level != 0).count());
            let mut sink = RateSink::frozen();
            let rate =
                block_rate_of_writer(&mut syntax, &mut sink, &tx, &levels, false, None).unwrap();
            let error = |levels: &[i32]| -> i64 {
                let kept =
                    |pos: usize| i64::from(b.quantizer(128).unwrap().dequant_at(pos, levels[pos]));
                let errors = coeffs.iter().enumerate();
                errors
                    .map(|(pos, &c)| kept(pos) * (kept(pos) - 2 * i64::from(c)))
                    .sum()
            };
            match coded {
                Some(coded) => {
                    assert_eq!(coded, (rate, error(&levels)), "side {} {case}", 1 << log2);
                    priced += 1;
                }
                None => dropped += 1,
            }
            empty += usize::from(nonzero == 0);
            for (total, (levels, rate)) in totals.iter_mut().zip([
                (&deadzone, plain[0]),
                (&nearest, plain[1]),
                (&levels, rate),
            ]) {
                *total +=
                    (i128::from(error(levels)) << 16) + i128::from(lambda) * i128::from(rate.0);
            }
        }
        let [deadzone, nearest, chosen] = totals;
        assert!(chosen < deadzone && chosen < nearest, "{log2}: {totals:?}");
    }
    assert!(
        priced > 0 && dropped > 0 && empty > 0,
        "{priced} {dropped} {empty}"
    );
}

/// The trait needs no new facade API: a model on today's rows plugs in.
#[test]
fn facade_rows_back_the_rate_model() {
    let mut rng = Residuals(7);
    for tx_size in 0..4 {
        let log2 = tx_size as u32 + 2;
        let tx = TransformBlock {
            tx_type: TxType::DctDct,
            plane: 0,
            x: 0,
            y: 0,
            tx_size,
            fills_block: true,
            ist: crate::encoder_syntax::Ist::OFF,
            cctx: 0,
        };
        let mut rates = FacadeRates {
            syntax: key_frame_syntax(EncoderToolFlags::default()),
            tx,
        };
        let b = RdoqBlock {
            dc_q2: 160,
            ac_q2: 160,
            dq_denom: Quantizer::dq_denom_without_tcq(log2, log2),
            log2_width: log2,
            log2_height: log2,
            ..small_block()
        };
        let coeffs: Vec<i32> = rng
            .block(1 << log2, 1 << log2)
            .iter()
            .map(|v| v * 40)
            .collect();
        let (mut levels, mut dequant) = (vec![0; coeffs.len()], vec![0; coeffs.len()]);
        let eob = rdoq(
            (&SimdKernels, crate::test_simd_backend()),
            &b,
            &coeffs,
            &mut rates,
            2000,
            &mut levels,
            &mut dequant,
        );
        assert!(eob.unwrap().0 > 0);
    }
}

proptest! {
    #[test]
    fn simd_matches_scalar((b, coeffs, lambda) in case()) {
        prop_assert_eq!(run(&SimdKernels, &b, &coeffs, lambda), run(&ScalarKernels, &b, &coeffs, lambda));
    }

    #[test]
    fn levels_are_writable_and_exactly_reconstructed((b, coeffs, lambda) in case()) {
        let (levels, dequant, eob) = run(&SimdKernels, &b, &coeffs, lambda);
        let (nearest, _) = quantize(&b, 128, &coeffs);
        let scan = level_grid(&b).unwrap().scan();
        let last = scan.iter().rposition(|&pos| levels[usize::from(pos)] != 0).map_or(0, |l| l + 1);
        prop_assert_eq!(eob, last);
        for (i, ((&level, &dq), &l)) in levels.iter().zip(&dequant).zip(&nearest).enumerate() {
            let q2 = if i == 0 { b.dc_q2 } else { b.ac_q2 };
            prop_assert!(level.unsigned_abs() < 1 << 20);
            prop_assert!(level == 0 || level.signum() == l.signum());
            prop_assert!(level.unsigned_abs() <= l.unsigned_abs());
            prop_assert!(l.unsigned_abs() - level.unsigned_abs() <= 1 || level == 0);
            prop_assert_eq!(dq, dequant_coefficient(level, q2, b.dq_denom, b.bit_depth));
        }
        let scan_len = scan.len();
        let mut checked = CheckedRates { block: b, scan };
        let mut levels2 = vec![0; scan_len];
        let mut dequant2 = vec![0; scan_len];
        rdoq((&SimdKernels, crate::test_simd_backend()), &b, &coeffs, &mut checked, lambda, &mut levels2, &mut dequant2).unwrap();
    }

    #[test]
    fn lambda_zero_is_round_to_nearest((b, coeffs, _) in case()) {
        let (levels, dequant, _) = run(&ScalarKernels, &b, &coeffs, 0);
        prop_assert_eq!((levels, dequant), quantize(&b, 128, &coeffs));
    }
}

/// The § 5.20.7.27 rule for a luma block: the levels after scan index 0 hide
/// the parity of its level once `PHTHRESH` (4) of them are nonzero; each adds
/// the parity of its level capped at 6.
fn rule_holds(scan: &[u16], levels: &[i32]) -> bool {
    let mut parity = levels[usize::from(scan[0])].unsigned_abs();
    let mut count = 0;
    for &pos in &scan[1..] {
        let v = levels[usize::from(pos)].unsigned_abs();
        parity ^= v.min(6);
        count += usize::from(v != 0);
    }
    count < 4 || parity & 1 == 0
}

proptest! {
    /// The fix-up moves one level by one, only when the rule fails, keeps the
    /// exact reconstruction, and without rates moves only scan index 0.
    #[test]
    fn parity_fixup_keeps_the_rule((b, coeffs, lambda) in case(), exact in any::<bool>()) {
        let (mut levels, mut dequant, end) = run(&ScalarKernels, &b, &coeffs, lambda);
        let scan = level_grid(&b).unwrap().scan();
        let before = levels.clone();
        let held = rule_holds(scan, &levels);
        let mut approx = ApproxCoeffRates;
        let count = levels.iter().filter(|&&v| v != 0).count();
        let rates = exact.then_some((&mut approx, QuantizedSpan::Nonzero(crate::test_simd_backend(), count)));
        let holds = |l: &[i32]| Ok::<_, KernelError>(rule_holds(scan, l));
        let mut known = before.clone();
        let mut dq = dequant.clone();
        let delta = hide_parity(holds, &b, &coeffs, rates, lambda, (&mut levels, &mut dequant)).unwrap();
        if exact {
            let rates = Some((&mut approx, QuantizedSpan::End(end)));
            let moved = hide_parity(holds, &b, &coeffs, rates, lambda, (&mut known, &mut dq)).unwrap();
            prop_assert_eq!((delta, &levels, &dequant), (moved, &known, &dq));
        }
        prop_assert!(rule_holds(scan, &levels));
        let changed: Vec<_> = (0..levels.len()).filter(|&i| levels[i] != before[i]).collect();
        prop_assert_eq!(changed.len(), usize::from(!held));
        for i in changed {
            prop_assert_eq!((levels[i] - before[i]).abs(), 1);
            prop_assert!(exact || i == usize::from(scan[0]));
        }
        for (i, (&level, &dq)) in levels.iter().zip(&dequant).enumerate() {
            let q2 = if i == 0 { b.dc_q2 } else { b.ac_q2 };
            prop_assert_eq!(dq, dequant_coefficient(level, q2, b.dq_denom, b.bit_depth));
        }
    }
}

#[test]
fn parity_fixup_skips_clipped_ac_and_breaks_dc_ties() {
    let (mut levels, mut target) = ([6; 16], [56; 16]);
    (levels[0], target[0]) = (1, 8);
    let scan = level_grid(&small_block()).unwrap().scan();
    let holds = |l: &[i32]| Ok(rule_holds(scan, l));
    let mut fix = |dq: &mut [i32]| {
        let rates = Some((&mut ApproxCoeffRates, QuantizedSpan::End(16)));
        let buffers = (&mut levels[..], dq);
        hide_parity(holds, &small_block(), &target, rates, 0, buffers)
    };
    assert_eq!(fix(&mut []), Err(KernelError::HiddenParity));
    let mut dq = [48; 16];
    assert_eq!(fix(&mut dq), Ok(64 << 16));
    assert_eq!((levels[0], dq[0]), (0, 0));
}

fn small_block() -> RdoqBlock<'static> {
    RdoqBlock {
        dc_q2: 64,
        ac_q2: 64,
        dq_denom: 1,
        bit_depth: BitDepth::Eight,
        log2_width: 2,
        log2_height: 2,
        plane: 0,
        tx_type: TxType::DctDct,
        qm: None,
    }
}

#[test]
fn ties_keep_the_later_end_of_block() {
    for previous in [0, 1] {
        let mut b = small_block();
        let pos = usize::from(level_grid(&b).unwrap().scan()[previous]);
        let mut expected = vec![0; 16];
        expected[0] = previous as i32;
        let before = block_rate(&b, &expected, &mut ApproxCoeffRates);
        expected[pos] = -1;
        let extra_rate = block_rate(&b, &expected, &mut ApproxCoeffRates) - before;
        let tie_lambda = extra_rate << 16;
        b.ac_q2 = 8 * extra_rate as u32;
        b.dc_q2 = if previous == 0 { b.ac_q2 } else { 8 * 4096 };
        let mut coeffs = vec![0; 16];
        coeffs[0] = 4096;
        coeffs[pos] = -(extra_rate as i32);
        let price = |delta| run(&SimdKernels, &b, &coeffs, tie_lambda + delta);
        assert_eq!(price(0), (expected.clone(), coeffs.clone(), previous + 1));
        let shorter = price(1);
        expected[pos] = 0;
        coeffs[pos] = 0;
        assert_eq!(shorter, (expected, coeffs, previous));
    }
}

#[test]
fn huge_lambda_codes_nothing() {
    let b = small_block();
    let coeffs = [40, -24, 16, 9, 0, 3, -2, 1, 0, 0, 0, 0, 0, 0, 0, 1];
    assert!(run(&SimdKernels, &b, &coeffs, 0).2 > 0);
    assert_eq!(
        run(&SimdKernels, &b, &coeffs, u64::MAX >> 8),
        (vec![0; 16], vec![0; 16], 0)
    );
}

#[test]
fn rejects_invalid_blocks() {
    for (width, n, len) in [(6, 16, 16), (2, 15, 16), (2, 16, 8)] {
        let mut b = small_block();
        b.log2_width = width;
        assert!(
            rdoq(
                (&SimdKernels, crate::test_simd_backend()),
                &b,
                &[0; 16][..n],
                &mut ApproxCoeffRates,
                1,
                &mut [0; 16][..len],
                &mut [0; 16]
            )
            .is_err()
        );
    }
}

/// A smooth gradient plus noise, like an intra prediction residual.
struct Residuals(u64);

impl Residuals {
    fn next(&mut self, range: i32) -> i32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % (2 * range as u64 + 1)) as i32 - range
    }

    fn block(&mut self, width: usize, height: usize) -> Vec<i32> {
        let (gx, gy, offset, noise) = (
            self.next(6),
            self.next(6),
            self.next(20),
            self.next(8).abs() + 1,
        );
        (0..height)
            .flat_map(|y| (0..width).map(move |x| (x as i32, y as i32)))
            .map(|(x, y)| {
                gx * (2 * x - width as i32) / 4 + gy * (2 * y - height as i32) / 4 + offset
            })
            .map(|v| v + self.next(noise))
            .collect()
    }
}

/// Summed `(D, R, J)` of one method.
#[derive(Default)]
struct Totals {
    distortion: u128,
    rate: u64,
    cost: u128,
}

impl Totals {
    fn add(
        &mut self,
        b: &RdoqBlock<'_>,
        coeffs: &[i32],
        (levels, dequant): (&[i32], &[i32]),
        lambda: u64,
    ) {
        let d: u128 = coeffs
            .iter()
            .zip(dequant)
            .map(|(&c, &dq)| u128::from((i64::from(c) - i64::from(dq)).unsigned_abs().pow(2)))
            .sum();
        let r = block_rate(b, levels, &mut ApproxCoeffRates);
        self.distortion += d;
        self.rate += r;
        self.cost += (d << 16) + u128::from(lambda) * u128::from(r);
    }
}

/// D + lambda * R under [`ApproxCoeffRates`] against the encoder's deadzone
/// (96/256) and round-to-nearest quantizers. `lambda` is `0.156 * step^2`, with
/// `step` the AC reconstruction step in transform units. Prints the totals.
#[test]
fn rdoq_lowers_rd_cost_on_natural_residuals() {
    let bd = BitDepth::Eight;
    let mut rng = Residuals(0x9E37_79B9_7F4A_7C15);
    for qindex in [40, 100, 160, 220] {
        let mut totals: [Totals; 3] = Default::default();
        for (log2_w, log2_h) in [(2, 2), (3, 3), (4, 4), (5, 5), (3, 4), (4, 2)] {
            let (params, tx) = dct_recon_params(qindex, PlaneId::Y, log2_w, log2_h, bd).unwrap();
            let forward =
                ForwardTransform2d::new(log2_w, log2_h, tx.row_type, tx.col_type, bd).unwrap();
            let b = RdoqBlock {
                dc_q2: params.dc_quant,
                ac_q2: params.ac_quant,
                dq_denom: params.dq_denom,
                bit_depth: bd,
                log2_width: log2_w,
                log2_height: log2_h,
                ..small_block()
            };
            let step_q3 = u64::from(b.ac_q2 / b.dq_denom);
            let lambda = step_q3 * step_q3 * 5 / 8;
            for _ in 0..40 {
                let residual = rng.block(1 << log2_w, 1 << log2_h);
                let mut coeffs = vec![0; residual.len()];
                SimdKernels
                    .forward_transform_2d(
                        crate::test_simd_backend(),
                        &forward,
                        &residual,
                        &mut coeffs,
                    )
                    .unwrap();
                let (dz, dz_dq) = quantize(&b, 96, &coeffs);
                let (nearest, nearest_dq) = quantize(&b, 128, &coeffs);
                let (rd, rd_dq, _) = run(&SimdKernels, &b, &coeffs, lambda);
                totals[0].add(&b, &coeffs, (&dz, &dz_dq), lambda);
                totals[1].add(&b, &coeffs, (&nearest, &nearest_dq), lambda);
                totals[2].add(&b, &coeffs, (&rd, &rd_dq), lambda);
            }
        }
        let [dz, nearest, rd] = &totals;
        eprintln!(
            "qindex {qindex}: J rdoq/deadzone {:.4} rdoq/nearest {:.4}; D {} {} {}; R bits {} {} {}",
            rd.cost as f64 / dz.cost as f64,
            rd.cost as f64 / nearest.cost as f64,
            dz.distortion,
            nearest.distortion,
            rd.distortion,
            dz.rate / 256,
            nearest.rate / 256,
            rd.rate / 256,
        );
        assert!(
            rd.cost < dz.cost && rd.cost < nearest.cost,
            "qindex {qindex}"
        );
    }
}
