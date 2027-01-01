// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::encoder_syntax::{
    InterMode, InterModes, InterPrediction, IntraMode, IntraModes, IntraTileSyntax, Partition,
    SharedRecon, TransformBlock, TxType, dct_recon_params,
};
use crate::headers::{
    EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, InterFrameParams,
    KeyFrameTxParams, build_encoder_sequence_header, build_inter_frame_header,
    build_key_frame_header,
};
use crate::rd::Bits;
use crate::rd::coeff_rate::{
    CdfCoeffRates, EobPolicy, RateSink, RowCaches, block_rate as block_rate_of_writer, typed_rate,
};
use crate::test_support::refs_for;
use proptest::prelude::*;
use splot_core::headers::frame::TxMode;
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
use splot_recon::{BitDepth, PlaneId, dequant_coefficient, max_quantizer_index, quantizer_value};

use super::super::{EncoderKernels, ForwardTransform2d, Quantizer, ScalarKernels, SimdKernels};
use super::{
    ApproxCoeffRates, BASE_SYMBOLS, BIT, BR_SYMBOLS, CoeffRates, KernelError, LevelContext,
    QuantizedSpan, RdoqBlock, Walk, base_levels, hide_parity, hide_parity_coded, level_grid, rdoq,
    rdoq_fsc,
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
                    freq_weight_alpha: 0,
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
        let costs = walk.costs(rates, c, c + 1 == eob, level, None, levels[pos] < 0);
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
    let (mut priced, mut trimmed, mut empty) = (0, 0, 0);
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
        let scan = crate::encoder_syntax::coefficient_scan(&tx).unwrap();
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
            let coded = coded.expect("rdoq_fsc always returns exact Coded after prefix pass");
            assert_eq!(coded, (rate, error(&levels)), "side {} {case}", 1 << log2);
            priced += 1;
            let nearest_first = scan.iter().position(|&pos| nearest[usize::from(pos)] != 0);
            let chosen_first = scan.iter().position(|&pos| levels[usize::from(pos)] != 0);
            trimmed += usize::from(nearest_first < chosen_first && chosen_first.is_some());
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
        priced > 0 && trimmed > 0 && empty > 0,
        "{priced} {trimmed} {empty}"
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
        let dq = dequant.clone();
        let delta = hide_parity(holds, &b, &coeffs, rates, lambda, (&mut levels, &mut dequant)).unwrap();
        if exact {
            let rates = Some((&mut approx, QuantizedSpan::End(end)));
            let (mut j_lvl, mut j_dq) = (before.clone(), dq.clone());
            let (moved, new_eob, opt_coded) = hide_parity_coded(
                holds,
                &b,
                &coeffs,
                rates,
                lambda,
                (&mut j_lvl, &mut j_dq),
            )
            .unwrap();
            prop_assert_eq!((delta, &levels, &dequant), (moved, &j_lvl, &j_dq));

            let hidden = |l: &[i32]| {
                scan[1..].iter().filter(|&&p| l[usize::from(p)] != 0).count() >= 4
            };
            let mut grid = level_grid(&b).unwrap();
            let mut walk = super::Walk::new(&b, &mut grid);
            let (j_bits, j_err, j_total) = super::eval_block_rates(
                &b,
                (&coeffs, &levels),
                &mut approx,
                lambda,
                (0, new_eob, hidden(&levels)),
                &mut walk,
            )
            .unwrap();
            if let Some(coded) = opt_coded {
                prop_assert_eq!(coded, (j_bits, j_err));
            }
            let exact_err: i64 = (0..levels.len())
                .map(|i| super::coeff_err_q16(coeffs[i], dequant[i]).0)
                .sum();
            prop_assert_eq!(j_err, exact_err);

            let (mut dc_lvl, mut dc_dq) = (before.clone(), dq);
            if hide_parity(holds, &b, &coeffs, None::<(&mut ApproxCoeffRates, QuantizedSpan)>, lambda, (&mut dc_lvl, &mut dc_dq)).is_ok() {
                let mut grid2 = level_grid(&b).unwrap();
                let mut walk2 = super::Walk::new(&b, &mut grid2);
                let dc_end = scan
                    .iter()
                    .rposition(|&p| dc_lvl[usize::from(p)] != 0)
                    .map_or(0, |l| l + 1);
                let (_, _, dc_total) = super::eval_block_rates(
                    &b,
                    (&coeffs, &dc_lvl),
                    &mut approx,
                    lambda,
                    (0, dc_end, hidden(&dc_lvl)),
                    &mut walk2,
                )
                .unwrap();
                prop_assert!(j_total <= dc_total);
            }
        }
        prop_assert!(rule_holds(scan, &levels));
        let changed: Vec<_> = (0..levels.len()).filter(|&i| levels[i] != before[i]).collect();
        if !exact {
            prop_assert_eq!(changed.len(), usize::from(!held));
            for i in changed {
                prop_assert_eq!((levels[i] - before[i]).abs(), 1);
                prop_assert_eq!(i, usize::from(scan[0]));
            }
        } else if held {
            prop_assert!(delta <= 0);
        } else {
            prop_assert!(!changed.is_empty());
            for i in changed {
                prop_assert!(i == usize::from(scan[0]) || (levels[i] - before[i]).abs() == 1);
            }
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
        freq_weight_alpha: 0,
    }
}

#[test]
fn approximate_rates_follow_the_transform_class() {
    for (tx_type, expected) in [
        (TxType::DctDct, (4, 1)),
        (TxType::HAdst, (2, 2)),
        (TxType::VFlipadst, (2, 3)),
    ] {
        let block = RdoqBlock {
            tx_type,
            ..small_block()
        };
        let mut grid = level_grid(&block).unwrap();
        let mut walk = Walk::new(&block, &mut grid);
        let (diagonal, two_right, two_down) = (walk.width + 1, 2, 2 * walk.width);
        walk.chosen[diagonal] = 2;
        walk.chosen[two_right] = 3;
        walk.chosen[two_down] = 5;
        assert_eq!(walk.classes(0, 0), expected);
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

struct PolicyRates {
    policy: EobPolicy,
    skip_cost: u32,
    eob_cost: u32,
    base_cost: [u32; BASE_SYMBOLS],
    br_cost: [u32; BR_SYMBOLS],
    sign_cost: [u32; 2],
}

impl Default for PolicyRates {
    fn default() -> Self {
        Self {
            policy: EobPolicy::UNCONSTRAINED,
            skip_cost: BIT,
            eob_cost: 2 * BIT,
            base_cost: [BIT / 4, BIT, 2 * BIT, 3 * BIT, 4 * BIT, 5 * BIT],
            br_cost: [BIT, 2 * BIT, 3 * BIT, 4 * BIT],
            sign_cost: [BIT, BIT],
        }
    }
}

impl CoeffRates for PolicyRates {
    fn eob(&mut self, _: &RdoqBlock<'_>, eob: usize) -> u32 {
        if eob == 0 {
            self.skip_cost
        } else {
            self.eob_cost + eob as u32 * BIT / 2
        }
    }

    fn base(&mut self, ctx: &LevelContext<'_>) -> [u32; BASE_SYMBOLS] {
        if ctx.is_last {
            let mut out = self.base_cost;
            out[0] = BIT * 100;
            out
        } else {
            self.base_cost
        }
    }

    fn br(&mut self, _: &LevelContext<'_>) -> [u32; BR_SYMBOLS] {
        self.br_cost
    }

    fn sign(&mut self, _: &LevelContext<'_>) -> u32 {
        (self.sign_cost[0] + self.sign_cost[1]) / 2
    }

    fn sign_for(&mut self, _: &LevelContext<'_>, negative: bool) -> u32 {
        self.sign_cost[usize::from(negative)]
    }

    fn eob_policy(&self) -> EobPolicy {
        self.policy
    }
}

struct NeighborCheckRates;

impl CoeffRates for NeighborCheckRates {
    fn eob(&mut self, _: &RdoqBlock<'_>, eob: usize) -> u32 {
        match eob {
            0 => 100 * BIT,
            1..=2 => BIT,
            _ => 2000 * BIT,
        }
    }

    fn base(&mut self, ctx: &LevelContext<'_>) -> [u32; BASE_SYMBOLS] {
        if ctx.is_last {
            [100 * BIT, BIT, 2 * BIT, 3 * BIT, 4 * BIT, 5 * BIT]
        } else {
            let extra = if ctx.base_class > 0 { 10 * BIT } else { 0 };
            [BIT / 4, BIT + extra, 2 * BIT, 3 * BIT, 4 * BIT, 5 * BIT]
        }
    }

    fn br(&mut self, _: &LevelContext<'_>) -> [u32; BR_SYMBOLS] {
        [BIT, 2 * BIT, 3 * BIT, 4 * BIT]
    }

    fn sign(&mut self, _: &LevelContext<'_>) -> u32 {
        BIT
    }
}

fn select_key_frame_syntax() -> (
    splot_core::headers::sequence::SequenceHeader,
    splot_core::headers::frame::FrameHeaderCore,
    crate::encoder_syntax::EncoderReferences,
    IntraTileSyntax,
) {
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            idtx_intra: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let core = build_key_frame_header(
        &seq.clone(),
        90,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams {
            tx_mode: TxMode::Select,
            reduced_tx_set: 0,
            ..KeyFrameTxParams::default()
        },
        &FrameTiles::default(),
    )
    .unwrap();
    let refs = refs_for(&seq);
    let syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
    (seq, core, refs, syntax)
}

#[test]
fn truncated_eob_rewalk_returns_exact_coded_and_contexts_across_classes() {
    let (seq, key_core, mut refs, mut syntax) = select_key_frame_syntax();
    let mut node = syntax.superblock_root(0, 0);
    syntax.begin_superblock(node);
    for half in [
        Partition::Horz,
        Partition::Vert,
        Partition::Horz,
        Partition::Vert,
    ] {
        node = syntax.children(node, half).unwrap()[0];
    }
    let leaf = syntax.leaf(node).unwrap();
    let planned_paeth = syntax
        .plan_leaf(
            &leaf,
            IntraModes {
                y_mode: IntraMode::Paeth,
                ..IntraModes::DC
            },
        )
        .unwrap();

    let check_truncation = |syn: &mut IntraTileSyntax, tx: TransformBlock, plane: usize| {
        let log2 = tx.tx_size as u32 + 2;
        let b = RdoqBlock {
            dc_q2: 64,
            ac_q2: 64,
            dq_denom: Quantizer::dq_denom_without_tcq(log2, log2),
            log2_width: log2,
            log2_height: log2,
            plane,
            tx_type: tx.tx_type,
            ..small_block()
        };
        let scan = level_grid(&b).unwrap().scan();
        let mut coeffs = vec![0i32; scan.len()];
        coeffs[usize::from(scan[0])] = 80;
        coeffs[usize::from(scan[1])] = 24;
        coeffs[usize::from(scan[4])] = 4;

        let mut rows = RowCaches::default();
        let policy = syn.eob_policy(&tx).unwrap_or_else(|e| {
            panic!(
                "{:?} tx_size={} plane={}: {e}",
                tx.tx_type, tx.tx_size, tx.plane
            )
        });
        let mut levels = vec![0; coeffs.len()];
        let mut dequant = vec![0; coeffs.len()];
        let (eob, coded) = {
            let mut rates = CdfCoeffRates::new(syn, &tx, &mut rows).with_eob_policy(policy);
            rdoq(
                (&SimdKernels, crate::test_simd_backend()),
                &b,
                &coeffs,
                &mut rates,
                4 << 8,
                &mut levels,
                &mut dequant,
            )
            .unwrap()
        };
        assert!(
            eob > 0 && eob < 5,
            "{:?} plane {plane}: eob={eob}",
            tx.tx_type
        );
        let (rate, error) = coded.expect("truncated EOB must return Some(Coded)");
        let mut sink = RateSink::frozen();
        let writer_rate =
            block_rate_of_writer(syn, &mut sink, &tx, &levels, false, Some(eob)).unwrap();
        let expected_rate = if plane == 0 {
            typed_rate(syn, &tx, (&levels, eob), rate).unwrap()
        } else {
            rate
        };
        assert_eq!(expected_rate, writer_rate, "{:?} plane {plane}", tx.tx_type);
        let expected_err: i64 = coeffs
            .iter()
            .zip(&dequant)
            .map(|(&c, &dq)| (i64::from(c) - i64::from(dq)).pow(2) - i64::from(c).pow(2))
            .sum();
        assert_eq!(error, expected_err);
    };

    check_truncation(
        &mut syntax,
        TransformBlock {
            tx_type: TxType::HDct,
            ..planned_paeth[0]
        },
        0,
    );
    check_truncation(
        &mut syntax,
        TransformBlock {
            tx_type: TxType::VDct,
            ..planned_paeth[0]
        },
        0,
    );
    let planned_dc = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap();
    check_truncation(
        &mut syntax,
        TransformBlock {
            tx_type: TxType::DctDct,
            ..planned_dc[1]
        },
        1,
    );

    let key_start = refs.frame_start(&key_core).unwrap();
    let (recon, tile_end) = syntax.finish();
    let settled = refs
        .settled(
            key_core,
            SharedRecon::new(recon.freeze()),
            &key_start,
            &[tile_end],
            &[],
        )
        .unwrap();
    refs.store(settled, Default::default()).unwrap();
    let inter_core = build_inter_frame_header(
        &seq,
        refs.header_view(),
        &InterFrameParams {
            base_q_idx: 90,
            order_hint: 1,
            refresh_frame_flags: 1 << 1,
            show_frame: true,
            tx: KeyFrameTxParams {
                tx_mode: TxMode::Select,
                reduced_tx_set: 2,
                ..KeyFrameTxParams::default()
            },
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    let mut inter_syntax = IntraTileSyntax::new(&seq, &inter_core.core, &refs, 0).unwrap();
    let mut inter_node = inter_syntax.superblock_root(0, 0);
    inter_syntax.begin_superblock(inter_node);
    for half in [
        Partition::Horz,
        Partition::Vert,
        Partition::Horz,
        Partition::Vert,
        Partition::Horz,
        Partition::Vert,
    ] {
        inter_node = inter_syntax.children(inter_node, half).unwrap()[0];
    }
    let inter_leaf = inter_syntax.leaf(inter_node).unwrap();
    let inter_planned = inter_syntax
        .plan_inter_leaf(
            &inter_leaf,
            InterPrediction::Single(InterModes {
                ref_frame: 0,
                mode: InterMode::Global,
                drl: 0,
                mv: crate::encoder_syntax::MotionVector::default(),
                filter: splot_recon::InterpolationFilter::EightTap,
                precision: None,
                amvd: false,
                interintra: None,
                bawp: None,
            }),
        )
        .unwrap();
    check_truncation(
        &mut inter_syntax,
        TransformBlock {
            tx_type: TxType::Idtx,
            ..inter_planned[0]
        },
        0,
    );

    let b = RdoqBlock {
        tx_type: TxType::Idtx,
        ..small_block()
    };
    let scan = level_grid(&b).unwrap().scan();
    let mut coeffs = vec![0i32; 16];
    coeffs[usize::from(scan[0])] = 80;
    coeffs[usize::from(scan[1])] = 16;
    coeffs[usize::from(scan[2])] = 80;
    let mut levels = vec![0; 16];
    let mut dequant = vec![0; 16];
    let (eob, coded) = rdoq(
        (&SimdKernels, crate::test_simd_backend()),
        &b,
        &coeffs,
        &mut NeighborCheckRates,
        8 << 8,
        &mut levels,
        &mut dequant,
    )
    .unwrap();
    assert_eq!(eob, 2);
    assert!(levels[usize::from(scan[1])] != 0);
    assert_eq!(
        coded.unwrap().0.0,
        block_rate(&b, &levels, &mut NeighborCheckRates)
    );
}

#[test]
fn skewed_sign_for_prices_dc_and_directional_axis_signs() {
    let (_, _, _, mut syntax) = select_key_frame_syntax();
    let mut node = syntax.superblock_root(0, 0);
    syntax.begin_superblock(node);
    for half in [
        Partition::Horz,
        Partition::Vert,
        Partition::Horz,
        Partition::Vert,
    ] {
        node = syntax.children(node, half).unwrap()[0];
    }
    let leaf = syntax.leaf(node).unwrap();
    let luma = syntax
        .plan_leaf(
            &leaf,
            IntraModes {
                y_mode: IntraMode::Paeth,
                ..IntraModes::DC
            },
        )
        .unwrap()[0];

    for (tx_type, axis_pos, (axis_r, axis_c)) in [
        (TxType::HDct, 16usize, (1, 0)),
        (TxType::VDct, 1usize, (0, 1)),
    ] {
        let tx = TransformBlock { tx_type, ..luma };
        let grid = crate::encoder_syntax::CoeffLevels::for_block(&tx).unwrap();
        if let Some(cdf) = syntax.sign_cdf_origin(&tx).unwrap() {
            cdf[0] = 32_500;
            cdf[1] = 32_768;
        }
        let axis_cdf = syntax
            .sign_cdf(&tx, &grid, (axis_r, axis_c))
            .unwrap()
            .unwrap();
        axis_cdf[0] = 32_500;
        axis_cdf[1] = 32_768;

        let b = RdoqBlock {
            dc_q2: 64,
            ac_q2: 64,
            dq_denom: 1,
            log2_width: 4,
            log2_height: 4,
            plane: 0,
            tx_type,
            ..small_block()
        };

        let mut rows = RowCaches::default();
        let policy = syntax.eob_policy(&tx).unwrap();
        let mut run_case = |target_tx: &TransformBlock,
                            target_b: &RdoqBlock<'_>,
                            target_pol,
                            coeffs: &[i32],
                            lam: u64| {
            let mut levels = vec![0; 256];
            let mut dequant = vec![0; 256];
            let (eob, coded) = {
                let mut r = CdfCoeffRates::new(&mut syntax, target_tx, &mut rows)
                    .with_eob_policy(target_pol);
                rdoq(
                    (&SimdKernels, crate::test_simd_backend()),
                    target_b,
                    coeffs,
                    &mut r,
                    lam,
                    &mut levels,
                    &mut dequant,
                )
                .unwrap()
            };
            let (rate, _) = coded.unwrap();
            let mut sink = RateSink::frozen();
            let writer =
                block_rate_of_writer(&mut syntax, &mut sink, target_tx, &levels, false, Some(eob))
                    .unwrap();
            let expected = typed_rate(&mut syntax, target_tx, (&levels, eob), rate).unwrap();
            assert_eq!(expected, writer);
            levels
        };

        let lambda_axis = (64 << 16) / 1100;
        let mut pos_coeffs = vec![0i32; 256];
        let mut neg_coeffs = vec![0i32; 256];
        pos_coeffs[0] = 40;
        neg_coeffs[0] = -40;
        pos_coeffs[axis_pos] = 8;
        neg_coeffs[axis_pos] = -8;
        pos_coeffs[17] = 40;
        neg_coeffs[17] = 40;

        let pos_levels = run_case(&tx, &b, policy, &pos_coeffs, lambda_axis);
        let neg_levels = run_case(&tx, &b, policy, &neg_coeffs, lambda_axis);
        assert!(
            pos_levels[axis_pos] > 0 && neg_levels[axis_pos] == 0,
            "{tx_type:?}: +={} -={}",
            pos_levels[axis_pos],
            neg_levels[axis_pos]
        );
    }

    let dc_tx = TransformBlock {
        tx_type: TxType::DctDct,
        ..luma
    };
    let dc_b = RdoqBlock {
        dc_q2: 64,
        ac_q2: 64,
        dq_denom: 1,
        log2_width: 4,
        log2_height: 4,
        plane: 0,
        tx_type: TxType::DctDct,
        ..small_block()
    };
    if let Some(cdf) = syntax.sign_cdf_origin(&dc_tx).unwrap() {
        cdf[0] = 32_500;
        cdf[1] = 32_768;
    }
    let mut sink = RateSink::frozen();
    let (mut pos_1, mut neg_1, zero_1) = (vec![0i32; 256], vec![0i32; 256], vec![0i32; 256]);
    (pos_1[0], neg_1[0]) = (1, -1);
    let r_zero = block_rate_of_writer(&mut syntax, &mut sink, &dc_tx, &zero_1, false, Some(0))
        .unwrap()
        .0;
    let r_pos = block_rate_of_writer(&mut syntax, &mut sink, &dc_tx, &pos_1, false, Some(1))
        .unwrap()
        .0;
    let r_neg = block_rate_of_writer(&mut syntax, &mut sink, &dc_tx, &neg_1, false, Some(1))
        .unwrap()
        .0;
    assert!(r_pos < r_neg);
    let lambda_dc = (64 << 16) / ((r_pos + r_neg) / 2 - r_zero);
    let dc_policy = syntax.eob_policy(&dc_tx).unwrap();
    let mut dc_rows = RowCaches::default();
    let mut run_dc = |coeffs: &[i32]| {
        let mut levels = vec![0; 256];
        let mut dequant = vec![0; 256];
        let (eob, coded) = {
            let mut r =
                CdfCoeffRates::new(&mut syntax, &dc_tx, &mut dc_rows).with_eob_policy(dc_policy);
            rdoq(
                (&SimdKernels, crate::test_simd_backend()),
                &dc_b,
                coeffs,
                &mut r,
                lambda_dc,
                &mut levels,
                &mut dequant,
            )
            .unwrap()
        };
        let (rate, _) = coded.unwrap();
        let mut sink = RateSink::frozen();
        let writer =
            block_rate_of_writer(&mut syntax, &mut sink, &dc_tx, &levels, false, Some(eob))
                .unwrap();
        let expected = typed_rate(&mut syntax, &dc_tx, (&levels, eob), rate).unwrap();
        assert_eq!(expected, writer);
        levels
    };

    let mut dc_only_pos = vec![0i32; 256];
    let mut dc_only_neg = vec![0i32; 256];
    dc_only_pos[0] = 8;
    dc_only_neg[0] = -8;
    let dc_pos_l = run_dc(&dc_only_pos);
    let dc_neg_l = run_dc(&dc_only_neg);
    assert!(dc_pos_l[0] > 0 && dc_neg_l[0] == 0);
}

#[test]
fn rate_cliff_candidates_jump_base_and_max_level_boundaries() {
    let b = RdoqBlock {
        dc_q2: 64,
        ac_q2: 64,
        dq_denom: 1,
        ..small_block()
    };
    let grid = level_grid(&b).unwrap();
    let scan = grid.scan();
    let hf_c = scan
        .iter()
        .position(|&p| !grid.is_low_frequency(usize::from(p) >> 2, usize::from(p) & 3, 0))
        .unwrap();

    let mut cliff_rates = PolicyRates {
        br_cost: [200 * BIT, 200 * BIT, 200 * BIT, 200 * BIT],
        ..PolicyRates::default()
    };
    let mut coeffs = vec![0i32; 16];
    coeffs[usize::from(scan[0])] = 56;
    coeffs[usize::from(scan[hf_c])] = 40;
    let mut levels = vec![0; 16];
    let mut dequant = vec![0; 16];
    let (eob, coded) = rdoq(
        (&SimdKernels, crate::test_simd_backend()),
        &b,
        &coeffs,
        &mut cliff_rates,
        4 << 8,
        &mut levels,
        &mut dequant,
    )
    .unwrap();
    assert_eq!(eob, hf_c + 1);
    assert_eq!(levels[usize::from(scan[0])], 4);
    assert_eq!(levels[usize::from(scan[hf_c])], 2);
    assert_eq!(
        coded.unwrap().0.0,
        block_rate(&b, &levels, &mut cliff_rates)
    );

    let mut golomb_rates = PolicyRates {
        base_cost: [BIT / 4, BIT, BIT, BIT, BIT, BIT],
        br_cost: [BIT, BIT, BIT, BIT],
        ..PolicyRates::default()
    };
    let mut g_coeffs = vec![0i32; 16];
    g_coeffs[usize::from(scan[0])] = 80;
    g_coeffs[usize::from(scan[hf_c])] = 64;
    let mut g_levels = vec![0; 16];
    let mut g_dequant = vec![0; 16];
    let (g_eob, g_coded) = rdoq(
        (&SimdKernels, crate::test_simd_backend()),
        &b,
        &g_coeffs,
        &mut golomb_rates,
        300 << 8,
        &mut g_levels,
        &mut g_dequant,
    )
    .unwrap();
    assert_eq!(g_eob, hf_c + 1);
    assert_eq!(g_levels[usize::from(scan[0])], 7);
    assert_eq!(g_levels[usize::from(scan[hf_c])], 5);
    assert_eq!(
        g_coded.unwrap().0.0,
        block_rate(&b, &g_levels, &mut golomb_rates)
    );
}

#[test]
fn eob_policy_enforces_eob1_ist_bounds_and_coded_purity() {
    let b = small_block();
    let scan = level_grid(&b).unwrap().scan();

    let mut eob1_blocked = PolicyRates {
        policy: EobPolicy {
            eob_1_allowed: false,
            ..EobPolicy::UNCONSTRAINED
        },
        skip_cost: 9 * BIT,
        ..PolicyRates::default()
    };
    let mut dc_coeffs = vec![0i32; 16];
    dc_coeffs[0] = 64;
    let mut levels = vec![7; 16];
    let mut dequant = vec![7; 16];
    let res = rdoq(
        (&SimdKernels, crate::test_simd_backend()),
        &b,
        &dc_coeffs,
        &mut eob1_blocked,
        0,
        &mut levels,
        &mut dequant,
    )
    .unwrap();
    assert_eq!(res, (0, Some((Bits(u64::from(9 * BIT)), 0))));
    assert!(levels.iter().all(|&v| v == 0));
    assert!(dequant.iter().all(|&v| v == 0));

    let mut ist_policy = PolicyRates {
        policy: EobPolicy {
            eob_1_allowed: false,
            type_cost_eob1: 0,
            type_cost_gt1: [3 * BIT; 3],
            tx_width_log2: 2,
            max_diag: 4,
            is_inter_luma: false,
            ist_cost: 5 * BIT,
            ist_min_eob: 4,
            ist_max_eob: 6,
            ist_required: true,
        },
        skip_cost: 500 * BIT,
        ..PolicyRates::default()
    };
    let mut short_coeffs = vec![0i32; 16];
    short_coeffs[usize::from(scan[0])] = 80;
    short_coeffs[usize::from(scan[2])] = 80;
    let mut s_levels = vec![7; 16];
    let mut s_dequant = vec![7; 16];
    let short_res = rdoq(
        (&SimdKernels, crate::test_simd_backend()),
        &b,
        &short_coeffs,
        &mut ist_policy,
        1 << 16,
        &mut s_levels,
        &mut s_dequant,
    )
    .unwrap();
    assert_eq!(short_res, (0, Some((Bits(u64::from(500 * BIT)), 0))));

    let mut long_coeffs = vec![0i32; 16];
    for &p in &scan[..8] {
        long_coeffs[usize::from(p)] = 40;
    }
    let mut l_levels = vec![0; 16];
    let mut l_dequant = vec![0; 16];
    let (l_eob, l_coded) = rdoq(
        (&SimdKernels, crate::test_simd_backend()),
        &b,
        &long_coeffs,
        &mut ist_policy,
        1 << 16,
        &mut l_levels,
        &mut l_dequant,
    )
    .unwrap();
    assert!((4..=6).contains(&l_eob), "IST eob={l_eob}");
    let (rate, err) = l_coded.unwrap();
    assert_eq!(rate.0, block_rate(&b, &l_levels, &mut ist_policy));
    let expected_err: i64 = long_coeffs
        .iter()
        .zip(&l_dequant)
        .map(|(&c, &dq)| (i64::from(c) - i64::from(dq)).pow(2) - i64::from(c).pow(2))
        .sum();
    assert_eq!(err, expected_err);
}

#[test]
fn fsc_zeros_large_levels_and_updates_dequant() {
    let b = RdoqBlock {
        dc_q2: 64,
        ac_q2: 64,
        dq_denom: 1,
        tx_type: TxType::Idtx,
        ..small_block()
    };
    let quantizer = b.quantizer(128).unwrap();
    let mut costs = super::FscCosts::default();
    for row in &mut costs.base {
        *row = [BIT / 4, 2 * BIT, 3 * BIT, 4 * BIT];
    }
    for row in &mut costs.br {
        *row = [20 * BIT, 20 * BIT, 20 * BIT, 20 * BIT];
    }
    for row in &mut costs.first {
        *row = [BIT, 2 * BIT, 3 * BIT];
    }
    for row in &mut costs.sign {
        *row = [BIT, BIT];
    }

    let mut coeffs = [0i32; 16];
    coeffs[0] = 96;
    coeffs[1] = 32;
    coeffs[5] = 56;
    for row in &mut costs.br {
        *row = [20 * BIT, 20 * BIT, 20 * BIT, 35 * BIT];
    }
    let (mut levels, mut dequant) = (vec![0; 16], vec![0; 16]);
    let (nonzero, coded) = rdoq_fsc(
        (&SimdKernels, crate::test_simd_backend()),
        &b,
        &coeffs,
        &costs,
        |n| if n == 0 { 200 * BIT } else { BIT },
        20 << 8,
        (&mut levels, &mut dequant),
    )
    .unwrap();
    assert!(nonzero > 0);
    assert!(coded.is_some());
    assert_eq!(levels[1], 2);
    assert_eq!(levels[5], 5);
    for (pos, (&level, &dq)) in levels.iter().zip(&dequant).enumerate() {
        assert_eq!(dq, quantizer.dequant_at(pos, level));
    }

    let mut zero_costs = costs.clone();
    for row in &mut zero_costs.base {
        *row = [BIT / 4, 20 * BIT, 20 * BIT, 20 * BIT];
    }
    let mut drop_coeffs = [0i32; 16];
    drop_coeffs[0] = 200;
    drop_coeffs[2] = 24;
    let (mut d_levels, mut d_dequant) = (vec![9; 16], vec![9; 16]);
    let (d_nonzero, d_coded) = rdoq_fsc(
        (&SimdKernels, crate::test_simd_backend()),
        &b,
        &drop_coeffs,
        &zero_costs,
        |n| if n == 0 { 500 * BIT } else { BIT },
        30 << 8,
        (&mut d_levels, &mut d_dequant),
    )
    .unwrap();
    assert_eq!(d_nonzero, 1);
    assert!(d_coded.is_some());
    assert_eq!(d_levels[2], 0);
    for (pos, (&level, &dq)) in d_levels.iter().zip(&d_dequant).enumerate() {
        assert_eq!(dq, quantizer.dequant_at(pos, level));
    }

    let (mut z_levels, mut z_dequant) = (vec![9; 16], vec![9; 16]);
    let z_res = rdoq_fsc(
        (&SimdKernels, crate::test_simd_backend()),
        &b,
        &coeffs,
        &costs,
        |n| if n == 0 { BIT / 4 } else { 100 * BIT },
        100 << 16,
        (&mut z_levels, &mut z_dequant),
    )
    .unwrap();
    assert_eq!(z_res, (0, Some((Bits(u64::from(BIT / 4)), 0))));
    assert!(z_levels.iter().all(|&v| v == 0));
    assert!(z_dequant.iter().all(|&v| v == 0));
}

#[test]
fn fsc_prefix_trim_and_inter_eob_policy_match_writer() {
    use crate::rd::coeff_rate::typed_rate;

    let mut syntax = key_frame_syntax(EncoderToolFlags {
        fsc: true,
        ..EncoderToolFlags::default()
    });
    let mut node = syntax.superblock_root(0, 0);
    syntax.begin_superblock(node);
    for half in [
        Partition::Horz,
        Partition::Vert,
        Partition::Horz,
        Partition::Vert,
    ] {
        node = syntax.children(node, half).unwrap()[0];
    }
    let leaf = syntax.leaf(node).unwrap();
    let tx = syntax
        .plan_leaf(
            &leaf,
            IntraModes {
                fsc: true,
                ..IntraModes::DC
            },
        )
        .unwrap()[0];
    let b = RdoqBlock {
        dc_q2: 320,
        ac_q2: 320,
        dq_denom: 1,
        log2_width: 4,
        log2_height: 4,
        tx_type: TxType::Idtx,
        ..small_block()
    };
    let mut coeffs = [0i32; 256];
    coeffs[0] = 24;
    coeffs[255] = 400;
    let mut rows = RowCaches::default();
    let (mut levels, mut dequant) = (vec![0; 256], vec![0; 256]);
    let (nonzero, coded) = {
        let mut rates = CdfCoeffRates::new(&mut syntax, &tx, &mut rows);
        let costs = rates.fsc().unwrap();
        rdoq_fsc(
            (&SimdKernels, crate::test_simd_backend()),
            &b,
            &coeffs,
            &costs,
            |n| rates.eob(&b, n),
            1600 * 40,
            (&mut levels, &mut dequant),
        )
        .unwrap()
    };
    assert_eq!(nonzero, 1);
    assert_eq!(levels[0], 0);
    assert!(levels[255] > 0);
    let mut sink = RateSink::frozen();
    let writer_rate =
        block_rate_of_writer(&mut syntax, &mut sink, &tx, &levels, false, None).unwrap();
    let coded = coded.expect("trimmed prefix still returns exact Coded");
    assert_eq!(coded.0, writer_rate);

    let seq = crate::headers::build_encoder_sequence_header(&crate::headers::EncoderStreamParams {
        width: 128,
        height: 128,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            fsc: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let mut refs = crate::test_support::refs_for(&seq);
    let key_core = crate::headers::build_key_frame_header(
        &seq,
        90,
        0,
        &crate::headers::FrameFilterParams::default(),
        crate::headers::KeyFrameTxParams::default(),
        &crate::headers::FrameTiles::default(),
    )
    .unwrap();
    let key_start = refs.frame_start(&key_core).unwrap();
    let ks = IntraTileSyntax::with_start(&seq, &key_core, &refs, &key_start, 0).unwrap();
    let (recon, tend) = ks.finish();
    let settled = refs
        .settled(
            key_core,
            crate::encoder_syntax::SharedRecon::new(recon.freeze()),
            &key_start,
            &[tend],
            &[],
        )
        .unwrap();
    refs.store(settled, Default::default()).unwrap();
    let inter_core = crate::headers::build_inter_frame_header(
        &seq,
        refs.header_view(),
        &crate::headers::InterFrameParams {
            base_q_idx: 90,
            order_hint: 1,
            refresh_frame_flags: 1 << 1,
            show_frame: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut isyn = IntraTileSyntax::new(&seq, &inter_core.core, &refs, 0).unwrap();
    let iroot = isyn.superblock_root(0, 0);
    isyn.begin_superblock(iroot);
    let mut ileaf_node = iroot;
    for half in [
        Partition::Horz,
        Partition::Vert,
        Partition::Horz,
        Partition::Vert,
    ] {
        ileaf_node = isyn.children(ileaf_node, half).unwrap()[0];
    }
    let ileaf = isyn.leaf(ileaf_node).unwrap();
    let iblocks = isyn
        .plan_inter_leaf(
            &ileaf,
            crate::encoder_syntax::InterPrediction::Single(crate::encoder_syntax::InterModes {
                ref_frame: 0,
                mode: crate::encoder_syntax::InterMode::Global,
                drl: 0,
                mv: crate::encoder_syntax::MotionVector::default(),
                filter: splot_recon::InterpolationFilter::EightTap,
                precision: None,
                amvd: false,
                interintra: None,
                bawp: None,
            }),
        )
        .unwrap();
    let itx = TransformBlock {
        tx_type: TxType::Idtx,
        ..iblocks[0]
    };
    assert!(isyn.uses_fsc(&itx));
    let mut irows = RowCaches::default();
    let ipolicy = isyn.quant_eob_policy(&itx, &mut irows).unwrap();
    assert_eq!(ipolicy, EobPolicy::UNCONSTRAINED);
    let (ilog2_w, ilog2_h) = crate::encoder_syntax::tx_log2(itx.tx_size).unwrap();
    let ib = RdoqBlock {
        dc_q2: 320,
        ac_q2: 320,
        dq_denom: 1,
        log2_width: ilog2_w,
        log2_height: ilog2_h,
        tx_type: TxType::Idtx,
        ..small_block()
    };
    let ilen = 1usize << (ilog2_w + ilog2_h);
    let mut icoeffs = vec![0i32; ilen];
    icoeffs[0] = 24;
    icoeffs[ilen - 2] = 400;
    icoeffs[ilen - 1] = 400;
    let (mut ilevels, mut idequant) = (vec![0; ilen], vec![0; ilen]);
    let (inz, icoded) = {
        let mut irates = CdfCoeffRates::new(&mut isyn, &itx, &mut irows);
        let icosts = irates.fsc().unwrap();
        rdoq_fsc(
            (&SimdKernels, crate::test_simd_backend()),
            &ib,
            &icoeffs,
            &icosts,
            |n| irates.eob(&ib, n),
            1600 * 40,
            (&mut ilevels, &mut idequant),
        )
        .unwrap()
    };
    assert!(inz >= 2);
    assert_eq!(ilevels[0], 0);
    let icoded = icoded.expect("inter FSC returns exact untyped Coded");
    let typed = typed_rate(&mut isyn, &itx, (&ilevels, inz), icoded.0).unwrap();
    let mut isink = RateSink::frozen();
    let iwalked = block_rate_of_writer(&mut isyn, &mut isink, &itx, &ilevels, false, None).unwrap();
    assert_eq!(typed, iwalked);
}

#[test]
fn hidden_dc_signs_and_1d_coded_match_writer() {
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 128,
        height: 128,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            parity_hiding: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let refs = refs_for(&seq);
    let key_core = build_key_frame_header(
        &seq,
        100,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams {
            tx_mode: TxMode::Select,
            reduced_tx_set: 0,
            ..KeyFrameTxParams::default()
        },
        &FrameTiles::default(),
    )
    .unwrap();
    let start = refs.frame_start(&key_core).unwrap();
    let mut syntax = IntraTileSyntax::with_start(&seq, &key_core, &refs, &start, 0).unwrap();
    let mut node = syntax.superblock_root(0, 0);
    syntax.begin_superblock(node);
    for half in [
        Partition::Horz,
        Partition::Vert,
        Partition::Horz,
        Partition::Vert,
    ] {
        node = syntax.children(node, half).unwrap()[0];
    }
    let leaf = syntax.leaf(node).unwrap();
    let base_tx = syntax
        .plan_leaf(
            &leaf,
            IntraModes {
                y_mode: IntraMode::Paeth,
                ..IntraModes::DC
            },
        )
        .unwrap()[0];
    let (log2_w, log2_h) = crate::encoder_syntax::tx_log2(base_tx.tx_size).unwrap();
    let mut grid = level_grid(&RdoqBlock {
        log2_width: log2_w,
        log2_height: log2_h,
        tx_type: TxType::HDct,
        ..small_block()
    })
    .unwrap();
    grid.set_hidden(true);
    syntax.sign_cdf(&base_tx, &grid, (0, 0)).unwrap().unwrap()[0] = 30_000;
    let mut rows = RowCaches::default();
    let (plain_signs, hidden_signs) = {
        let mut r = CdfCoeffRates::new(&mut syntax, &base_tx, &mut rows).with_parity_hiding(true);
        grid.set_hidden(false);
        let p = r.sign(&LevelContext {
            levels: &grid,
            c: 0,
            row: 0,
            col: 0,
            is_lf: true,
            is_last: false,
            base_class: 0,
            br_class: 0,
        });
        grid.set_hidden(true);
        let h = r.sign(&LevelContext {
            levels: &grid,
            c: 0,
            row: 0,
            col: 0,
            is_lf: true,
            is_last: false,
            base_class: 0,
            br_class: 0,
        });
        (p, h)
    };
    assert_ne!(plain_signs, hidden_signs);

    let len = 1usize << (log2_w + log2_h);
    for tx_type in [TxType::DctDct, TxType::HDct, TxType::VDct] {
        let btx = TransformBlock { tx_type, ..base_tx };
        let blk = RdoqBlock {
            dc_q2: 96,
            ac_q2: 96,
            dq_denom: 1,
            bit_depth: BitDepth::Eight,
            log2_width: log2_w,
            log2_height: log2_h,
            plane: 0,
            tx_type,
            qm: None,
            freq_weight_alpha: 0,
        };
        let mut coeffs = vec![0i32; len];
        coeffs[0] = 48;
        for (i, slot) in coeffs[1..len.min(10)].iter_mut().enumerate() {
            *slot = if i % 2 == 0 { 24 } else { -24 };
        }
        let (mut levels, mut dequant) = (vec![0; len], vec![0; len]);
        let parity = syntax.parity_hiding(&btx).unwrap();
        let (new_eob, final_coded) = {
            let mut rows = RowCaches::default();
            let policy = syntax.quant_eob_policy(&btx, &mut rows).unwrap();
            let mut rates = CdfCoeffRates::new(&mut syntax, &btx, &mut rows)
                .with_eob_policy(policy)
                .with_parity_hiding(true);
            let (eob, coded) = rdoq(
                (&SimdKernels, crate::test_simd_backend()),
                &blk,
                &coeffs,
                &mut rates,
                1600,
                &mut levels,
                &mut dequant,
            )
            .unwrap();
            let (_, new_eob, opt_coded) = hide_parity_coded(
                |l| Ok::<_, KernelError>(parity.holds(l).unwrap()),
                &blk,
                &coeffs,
                Some((&mut rates, QuantizedSpan::End(eob))),
                1600,
                (&mut levels, &mut dequant),
            )
            .unwrap();
            (
                new_eob,
                opt_coded
                    .or(coded)
                    .expect("parity block keeps exact coded rate"),
            )
        };
        assert!(parity.holds(&levels).unwrap());
        let typed = typed_rate(&mut syntax, &btx, (&levels, new_eob), final_coded.0).unwrap();
        let mut sink = RateSink::frozen();
        let walked =
            block_rate_of_writer(&mut syntax, &mut sink, &btx, &levels, false, None).unwrap();
        assert_eq!(typed, walked, "{tx_type:?}");
    }
}

#[test]
fn joint_parity_unhide_and_ist_eob_constraints() {
    struct IstPolicyRates(EobPolicy);
    impl CoeffRates for IstPolicyRates {
        fn eob(&mut self, block: &RdoqBlock<'_>, eob: usize) -> u32 {
            ApproxCoeffRates.eob(block, eob)
        }
        fn base(&mut self, ctx: &LevelContext<'_>) -> [u32; BASE_SYMBOLS] {
            ApproxCoeffRates.base(ctx)
        }
        fn br(&mut self, ctx: &LevelContext<'_>) -> [u32; BR_SYMBOLS] {
            ApproxCoeffRates.br(ctx)
        }
        fn sign(&mut self, ctx: &LevelContext<'_>) -> u32 {
            ApproxCoeffRates.sign(ctx)
        }
        fn eob_policy(&self) -> EobPolicy {
            self.0
        }
    }

    let blk = small_block();
    let scan = level_grid(&blk).unwrap().scan();

    let mut coeffs4 = [0i32; 16];
    let mut levels4 = [0i32; 16];
    let mut dq4 = [0i32; 16];
    coeffs4[usize::from(scan[0])] = 8;
    levels4[usize::from(scan[0])] = 1;
    dq4[usize::from(scan[0])] = 8;
    for &p in &scan[1..=3] {
        coeffs4[usize::from(p)] = 16;
        levels4[usize::from(p)] = 2;
        dq4[usize::from(p)] = 16;
    }
    coeffs4[usize::from(scan[4])] = 1;
    levels4[usize::from(scan[4])] = 1;
    dq4[usize::from(scan[4])] = 8;

    let (mut dc_lvl, mut dc_dq) = (levels4, dq4);
    let dc_delta = hide_parity(
        |l| Ok::<_, KernelError>(rule_holds(scan, l)),
        &blk,
        &coeffs4,
        None::<(&mut ApproxCoeffRates, QuantizedSpan)>,
        4096,
        (&mut dc_lvl, &mut dc_dq),
    )
    .unwrap();
    let (mut j_lvl, mut j_dq) = (levels4, dq4);
    let (j_delta, new_eob, _) = hide_parity_coded(
        |l| Ok::<_, KernelError>(rule_holds(scan, l)),
        &blk,
        &coeffs4,
        Some((&mut ApproxCoeffRates, QuantizedSpan::End(5))),
        4096,
        (&mut j_lvl, &mut j_dq),
    )
    .unwrap();
    assert!(rule_holds(scan, &j_lvl));
    assert_eq!(new_eob, 4);
    assert_eq!(j_lvl[usize::from(scan[4])], 0);
    assert!(j_delta < dc_delta);

    let mut coeffs5 = coeffs4;
    let mut levels5 = levels4;
    let mut dq5 = dq4;
    for &p in &scan[1..=5] {
        coeffs5[usize::from(p)] = 8;
        levels5[usize::from(p)] = 1;
        dq5[usize::from(p)] = 8;
    }
    coeffs5[usize::from(scan[4])] = 1;
    coeffs5[usize::from(scan[5])] = 1;
    let (_, eob5, _) = hide_parity_coded(
        |l| Ok::<_, KernelError>(rule_holds(scan, l)),
        &blk,
        &coeffs5,
        Some((&mut ApproxCoeffRates, QuantizedSpan::End(6))),
        8192,
        (&mut levels5, &mut dq5),
    )
    .unwrap();
    assert!(rule_holds(scan, &levels5));
    assert_eq!(eob5, 4);
    assert_eq!(
        scan[1..]
            .iter()
            .filter(|&&p| levels5[usize::from(p)] != 0)
            .count(),
        3
    );

    let ist_policy = EobPolicy {
        ist_required: true,
        ist_min_eob: 6,
        ist_max_eob: 16,
        ..EobPolicy::UNCONSTRAINED
    };
    let mut ist_rates = IstPolicyRates(ist_policy);
    let mut ilvl = [0i32; 16];
    let mut idq = [0i32; 16];
    let mut icoeffs = [0i32; 16];
    icoeffs[0] = 8;
    ilvl[0] = 1;
    idq[0] = 8;
    for &p in &scan[1..=4] {
        icoeffs[usize::from(p)] = 16;
        ilvl[usize::from(p)] = 2;
        idq[usize::from(p)] = 16;
    }
    icoeffs[usize::from(scan[5])] = 1;
    ilvl[usize::from(scan[5])] = 1;
    idq[usize::from(scan[5])] = 8;
    let (_, ist_eob, _) = hide_parity_coded(
        |l| Ok::<_, KernelError>(rule_holds(scan, l)),
        &blk,
        &icoeffs,
        Some((&mut ist_rates, QuantizedSpan::End(6))),
        8192,
        (&mut ilvl, &mut idq),
    )
    .unwrap();
    assert!(rule_holds(scan, &ilvl));
    assert!(ist_eob >= 6, "IST requires eob >= 6, got {ist_eob}");
}

#[test]
fn cdf_parity_hiding_neighbor_pred_delta_and_ac_promotion() {
    for bit_depth_idc in [BitDepthIdc::Eight, BitDepthIdc::Ten] {
        let bit_depth = if bit_depth_idc == BitDepthIdc::Eight {
            BitDepth::Eight
        } else {
            BitDepth::Ten
        };
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth: bit_depth_idc,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                parity_hiding: true,
                tcq: false,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let refs = refs_for(&seq);
        let frame = build_key_frame_header(
            &seq,
            120,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                tx_mode: TxMode::Select,
                reduced_tx_set: 0,
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &frame, &refs, 0).unwrap();
        let mut node = syntax.superblock_root(0, 0);
        syntax.begin_superblock(node);
        for half in [
            Partition::Horz,
            Partition::Vert,
            Partition::Horz,
            Partition::Vert,
        ] {
            node = syntax.children(node, half).unwrap()[0];
        }
        let leaf = syntax.leaf(node).unwrap();
        let blocks = syntax
            .plan_leaf(
                &leaf,
                IntraModes {
                    y_mode: IntraMode::Paeth,
                    ..IntraModes::DC
                },
            )
            .unwrap();
        let base_tx = blocks[0];
        let (log2_w, log2_h) = crate::encoder_syntax::tx_log2(base_tx.tx_size).unwrap();
        let (log2_w, log2_h) = (log2_w.min(5), log2_h.min(5));
        let len = 1usize << (log2_w + log2_h);
        let width = 1usize << log2_w;

        for tx_type in [TxType::DctDct, TxType::HDct, TxType::VDct] {
            let btx = TransformBlock { tx_type, ..base_tx };
            let blk = RdoqBlock {
                dc_q2: 96,
                ac_q2: 96,
                dq_denom: 1,
                bit_depth,
                log2_width: log2_w,
                log2_height: log2_h,
                plane: 0,
                tx_type,
                qm: None,
                freq_weight_alpha: 0,
            };
            let scan = level_grid(&blk).unwrap().scan();
            let parity = syntax.parity_hiding(&btx).unwrap();

            let mut coeffs = vec![0i32; len];
            coeffs[0] = 96;
            for &p in &scan[1..=4] {
                coeffs[usize::from(p)] = 96;
            }
            let neighbor_pos = match tx_type {
                TxType::DctDct | TxType::VDct => width,
                _ => 1,
            };
            let neighbor_c = scan
                .iter()
                .position(|&p| usize::from(p) == neighbor_pos)
                .unwrap();
            let step = dequant_coefficient(1, blk.q2(neighbor_pos), blk.dq_denom, bit_depth);
            coeffs[neighbor_pos] = (step / 2).max(1);

            let mut levels = vec![0i32; len];
            let mut dequant = vec![0i32; len];
            let end = neighbor_c.max(4) + 1;
            for &p in &scan[..=4] {
                let idx = usize::from(p);
                levels[idx] = 1;
                dequant[idx] = dequant_coefficient(1, blk.q2(idx), blk.dq_denom, bit_depth);
            }
            if !parity.holds(&levels).unwrap() {
                levels[0] = 2;
                dequant[0] = dequant_coefficient(2, blk.q2(0), blk.dq_denom, bit_depth);
            }

            let (_, new_eob, opt_coded) = {
                let mut rows = RowCaches::default();
                let policy = syntax.quant_eob_policy(&btx, &mut rows).unwrap();
                let mut rates = CdfCoeffRates::new(&mut syntax, &btx, &mut rows)
                    .with_eob_policy(policy)
                    .with_parity_hiding(true);
                hide_parity_coded(
                    |l| Ok::<_, KernelError>(parity.holds(l).unwrap()),
                    &blk,
                    &coeffs,
                    Some((&mut rates, QuantizedSpan::End(end))),
                    0,
                    (&mut levels, &mut dequant),
                )
                .unwrap()
            };
            assert!(parity.holds(&levels).unwrap());
            let coded = opt_coded.expect("non-trivial parity step returns coded stats");
            let expected_err: i64 = (0..len)
                .map(|i| super::coeff_err_q16(coeffs[i], dequant[i]).0)
                .sum();
            assert_eq!(coded.1, expected_err, "{bit_depth_idc:?}/{tx_type:?}");
            let typed = typed_rate(&mut syntax, &btx, (&levels, new_eob), coded.0).unwrap();
            let mut sink = RateSink::frozen();
            let walked =
                block_rate_of_writer(&mut syntax, &mut sink, &btx, &levels, false, None).unwrap();
            assert_eq!(typed, walked, "{bit_depth_idc:?}/{tx_type:?}");

            let mut p_coeffs = vec![0i32; len];
            let mut p_levels = vec![0i32; len];
            let mut p_dequant = vec![0i32; len];
            p_levels[0] = 1;
            p_dequant[0] = dequant_coefficient(1, blk.q2(0), blk.dq_denom, bit_depth);
            p_coeffs[0] = p_dequant[0];
            for &p in &[scan[1], scan[2], scan[3], scan[5]] {
                let idx = usize::from(p);
                p_levels[idx] = 2;
                p_dequant[idx] = dequant_coefficient(2, blk.q2(idx), blk.dq_denom, bit_depth);
                p_coeffs[idx] = p_dequant[idx];
            }
            let ac4 = usize::from(scan[4]);
            let ac4_step = dequant_coefficient(1, blk.q2(ac4), blk.dq_denom, bit_depth);
            p_coeffs[ac4] = (ac4_step * 2 / 5).max(1);
            let (_, p_eob, p_coded) = {
                let mut rows = RowCaches::default();
                let policy = syntax.quant_eob_policy(&btx, &mut rows).unwrap();
                let mut rates = CdfCoeffRates::new(&mut syntax, &btx, &mut rows)
                    .with_eob_policy(policy)
                    .with_parity_hiding(true);
                hide_parity_coded(
                    |l| Ok::<_, KernelError>(parity.holds(l).unwrap()),
                    &blk,
                    &p_coeffs,
                    Some((&mut rates, QuantizedSpan::End(6))),
                    0,
                    (&mut p_levels, &mut p_dequant),
                )
                .unwrap()
            };
            assert!(parity.holds(&p_levels).unwrap());
            assert_ne!(p_levels[ac4], 0, "0 -> 1 AC promotion should fire");
            if let Some(pc) = p_coded {
                let expected_p_err: i64 = (0..len)
                    .map(|i| super::coeff_err_q16(p_coeffs[i], p_dequant[i]).0)
                    .sum();
                assert_eq!(pc.1, expected_p_err);
                let typed_p = typed_rate(&mut syntax, &btx, (&p_levels, p_eob), pc.0).unwrap();
                let mut sink_p = RateSink::frozen();
                let walked_p =
                    block_rate_of_writer(&mut syntax, &mut sink_p, &btx, &p_levels, false, None)
                        .unwrap();
                assert_eq!(typed_p, walked_p);
            }
        }
    }
}

#[test]
fn freq_weight_q10_and_weighted_rdoq_preserve_unweighted_coded_distortion() {
    assert_eq!(super::freq_weight_q10(26, 100), super::MAX_W_Q10);
    assert_eq!(super::freq_weight_q10(30, 100), 1165);
    assert_eq!(super::freq_weight_q10(32, 100), 1024);
    assert_eq!(super::freq_weight_q10(48, 100), 455);
    assert_eq!(super::freq_weight_q10(64, 100), 256);
    assert_eq!(super::freq_weight_q10(64, 0), 1024);
    assert_eq!(super::freq_weight_q10(64, 50), 640);

    let mut weights = [32u8; 16];
    weights[15] = 64;
    let b_unweighted = RdoqBlock {
        dc_q2: 64,
        ac_q2: 64,
        qm: Some(&weights),
        freq_weight_alpha: 0,
        ..small_block()
    };
    let b_weighted = RdoqBlock {
        freq_weight_alpha: 100,
        ..b_unweighted
    };
    let mut coeffs = [0i32; 16];
    coeffs[0] = 48;
    coeffs[15] = 20;
    let lambda_q8 = 20 << 8;

    let expected_err = |c: &[i32], d: &[i32]| -> i64 {
        c.iter()
            .zip(d)
            .map(|(&x, &dq)| super::coeff_err_q16(x, dq).0)
            .sum()
    };
    let run_block = |blk: &RdoqBlock<'_>| {
        let (mut l, mut dq) = (vec![0; 16], vec![0; 16]);
        let (eob, coded) = rdoq(
            (&SimdKernels, crate::test_simd_backend()),
            blk,
            &coeffs,
            &mut ApproxCoeffRates,
            lambda_q8,
            &mut l,
            &mut dq,
        )
        .unwrap();
        assert_eq!(coded.unwrap().1, expected_err(&coeffs, &dq));
        (eob, l)
    };
    let (eob_u, l_unw) = run_block(&b_unweighted);
    let (eob_w, l_w) = run_block(&b_weighted);
    assert!(eob_u > 1 && l_unw[15] != 0 && eob_w < eob_u && l_w[15] == 0);

    let (mut hp_c, mut hp_l, mut hp_dq) = (vec![0i32; 16], vec![0i32; 16], vec![0i32; 16]);
    for &p in &[0usize, 1, 2, 4, 8] {
        hp_l[p] = if p == 0 { 1 } else { 2 };
        hp_dq[p] = dequant_coefficient(
            hp_l[p],
            b_weighted.q2(p),
            b_weighted.dq_denom,
            b_weighted.bit_depth,
        );
        hp_c[p] = hp_dq[p];
    }
    let holds = |l: &[i32]| {
        let p = l[1..]
            .iter()
            .fold(0u32, |a, &v| a ^ (v.unsigned_abs().min(4) & 1));
        Ok::<_, KernelError>((l[0].unsigned_abs() & 1) == p)
    };
    let (_, hp_eob, hp_coded) = hide_parity_coded(
        holds,
        &b_weighted,
        &hp_c,
        Some((&mut ApproxCoeffRates, QuantizedSpan::End(16))),
        lambda_q8,
        (&mut hp_l, &mut hp_dq),
    )
    .unwrap();
    assert!(holds(&hp_l).unwrap() && hp_eob <= 16);
    assert_eq!(hp_coded.unwrap().1, expected_err(&hp_c, &hp_dq));
}
