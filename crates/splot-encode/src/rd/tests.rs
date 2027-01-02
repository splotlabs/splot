// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::encoder_syntax::{
    IntraModes, IntraTileSyntax, TransformBlock, TxType, dct_recon_params,
};
use crate::headers::{
    EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
    build_encoder_sequence_header, build_key_frame_header,
};
use crate::symbol_encoder::tests::extreme_and_random_rows;
use crate::symbol_encoder::{SymbolEncoder, SymbolSink, adapt_cdf_u16};
use crate::test_support::{Rng, refs_for};
use proptest::prelude::*;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SequenceHeader, SuperblockSize};
use splot_core::symbol::Symbol;
use splot_recon::{BitDepth, PlaneId, transform_block_residual_with};

use super::coeff_rate::{RateSink, block_rate};
use super::*;
use crate::tile_writer::coeffs::adjusted_log2;
use crate::tile_writer::{
    KeyFrameTileWriter, LeafChoice, PARTITIONS, Partition, PartitionTree, ResidualCoder,
    SuperblockDecision, TransformDecision,
};

fn bits_f64(bits: Bits) -> f64 {
    bits.0 as f64 / 256.0
}

/// A valid `n`-symbol row: increasing cumulative values, a rate index, a zero count.
fn cdf_row() -> impl Strategy<Value = Vec<u16>> {
    (2usize..=8).prop_flat_map(|n| {
        (proptest::collection::vec(1u16..=4000, n - 1), 0u16..125).prop_map(move |(steps, rate)| {
            let mut row = Vec::with_capacity(n + 1);
            let mut acc = 0;
            for step in &steps[..n - 1] {
                acc += step;
                row.push(acc);
            }
            row.push(rate);
            row.push(0);
            row
        })
    })
}

proptest! {
    /// Costing each symbol with the row before it adapts, then adapting the row
    /// through the encoder, sums to the encoder's output length.
    #[test]
    fn symbol_costs_sum_to_the_encoded_length(
        rows in proptest::collection::vec(cdf_row(), 1..6),
        seed in any::<u64>(),
        len in 200usize..3000,
    ) {
        let mut rows = rows;
        let mut rng = Rng(seed | 1);
        let mut encoder = SymbolEncoder::new();
        let mut estimate = Bits::default();
        for _ in 0..len {
            let pick = rng.below(rows.len() as u64) as usize;
            let row = &mut rows[pick];
            let n = row.len() - 1;
            let symbol = (rng.below(n as u64) * rng.below(n as u64) / n as u64) as usize;
            estimate += symbol_cost(row, symbol);
            encoder.write_symbol_u16(row, Symbol::new(symbol as u8)).unwrap();
            if rng.below(8) == 0 {
                estimate += Bits::whole(3);
                encoder.write_literal(5, 3).unwrap();
            }
        }
        let actual = encoder.finish().unwrap().bytes().len() as f64 * 8.0;
        let estimate = bits_f64(estimate);
        prop_assert!(
            (estimate - actual).abs() <= 24.0 + actual * 0.004,
            "estimate {estimate} actual {actual}"
        );
    }
}

#[test]
fn symbol_cost_matches_known_probabilities() {
    assert_eq!(symbol_cost(&[16384, 0, 0], 0), Bits(258));
    assert_eq!(symbol_cost(&[16384, 0, 0], 1), Bits(255));
    assert!(symbol_cost(&[32767, 0, 0], 1) < Bits::whole(12));
    assert_eq!(symbol_cost(&[16384, 0, 0], 2), Bits::IMPOSSIBLE);
    assert_eq!(symbol_cost(&[0], 0), Bits::IMPOSSIBLE);
    assert_eq!(unary_cost(3, 6), Bits::whole(4));
    assert_eq!(unary_cost(6, 6), Bits::whole(6));
    assert_eq!(Bits::IMPOSSIBLE + Bits::whole(1), Bits::IMPOSSIBLE);
}

/// The fixed-arity path of [`RateSink`] prices and adapts a row as the general
/// one does.
#[test]
fn fixed_arity_rates_match_the_general_ones() {
    fn check<const N: usize>(rng: &mut Rng) {
        for row in extreme_and_random_rows(rng, N) {
            for symbol in 0..=N {
                let value = Symbol::new(symbol as u8);
                let (mut fixed, mut general) = (row.clone(), row.clone());
                let mut fast = RateSink::adapting();
                let done = fast.symbol_n::<N>(&mut fixed, value).is_ok();
                assert_eq!(done, symbol < N);
                assert_eq!(fast.bits, symbol_cost(&row, symbol), "{row:?} {symbol}");
                let _ = adapt_cdf_u16(&mut general, value);
                assert_eq!(fixed, general, "{row:?} {symbol}");
            }
        }
    }
    let mut rng = Rng(0x0c05);
    check::<2>(&mut rng);
    check::<3>(&mut rng);
    check::<4>(&mut rng);
    check::<6>(&mut rng);
}

#[test]
fn lambda_follows_the_sample_domain_step() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut previous = 0;
        for qindex in [20, 60, 120, 200, 255] {
            let lambda = Lambda::from_qindex(qindex, bit_depth).unwrap();
            assert!(lambda.sse_per_bit_q16() > previous);
            previous = lambda.sse_per_bit_q16();
        }
    }
    for (qindex, bit_depth) in [(120, BitDepth::Eight), (200, BitDepth::Ten)] {
        let (params, transform) = dct_recon_params(qindex, PlaneId::Y, 3, 3, bit_depth).unwrap();
        let mut levels = vec![0; 64];
        levels[1] = 1;
        let (mut dequant, mut residual) = (vec![0; 64], vec![0; 64]);
        transform_block_residual_with(
            crate::test_simd_backend(),
            &levels,
            &params,
            &transform,
            None,
            (&mut dequant, &mut [0; 1024]),
            &mut residual,
        )
        .unwrap();
        let energy: f64 = residual.iter().map(|&r| f64::from(r).powi(2)).sum();
        let step = f64::from(params.ac_quant) / 64.0;
        assert!(
            (energy / (step * step) - 1.0).abs() < 0.1,
            "qindex {qindex}: energy {energy} step {step}"
        );
    }
}

#[test]
fn rd_cost_is_exact_integer_arithmetic() {
    let lambda = Lambda {
        scale_q16: 1 << 16,
        step_sq_q12: 4 << 12,
    };
    assert_eq!(lambda.sse_per_bit_q16(), 4 << 16);
    let a = RdCost {
        distortion: 100,
        rate: Bits::whole(10),
    };
    let b = RdCost {
        distortion: 139,
        rate: Bits::whole(0),
    };
    assert_eq!(a.cost(lambda), 140 << 24);
    assert!(b.cost(lambda) < a.cost(lambda));
    assert_eq!((a + b).distortion, 239);
}

/// `with_scale_pct` returns `self` at `100`, scales `scale_q16` otherwise, and
/// clamps to at least `1`.
#[test]
fn lambda_with_scale_pct_scales_and_clamps() {
    let base = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
    assert_eq!(base.with_scale_pct(100), base);
    assert_eq!(
        base.with_scale_pct(65).sse_per_bit_q16(),
        (Lambda {
            scale_q16: (base.scale_q16 as u64 * 65 / 100) as u32,
            ..base
        })
        .sse_per_bit_q16()
    );
    assert_eq!(base.with_scale_pct(0).scale_q16, 1);
}

/// `for_chroma` is exact identity at 100% for every subsampling, attenuates
/// deviations by chroma density (`4:2:0` full, `4:2:2` half, `4:4:4` quarter),
/// and `plane_coefficient_q8` leaves luma untouched.
#[test]
fn chroma_lambda_attenuates_by_subsampling_and_is_identity_at_100() {
    let base = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
    for (sub_x, sub_y) in [(1, 1), (1, 0), (0, 0)] {
        assert_eq!(base.for_chroma(100, sub_x, sub_y), base);
        for plane in 0..3 {
            assert_eq!(
                base.plane_coefficient_q8(plane, 8, 100, (sub_x, sub_y)),
                base.coefficient_q8(8)
            );
        }
    }
    let l420 = base.for_chroma(60, 1, 1);
    let l422 = base.for_chroma(60, 1, 0);
    let l444 = base.for_chroma(60, 0, 0);
    assert_eq!(l420.scale_q16, base.scale_q16 * 60 / 100);
    assert_eq!(l422.scale_q16, base.scale_q16 * 80 / 100);
    assert_eq!(l444.scale_q16, base.scale_q16 * 90 / 100);
    assert!(l420.sse_per_bit_q16() < l422.sse_per_bit_q16());
    assert!(l422.sse_per_bit_q16() < l444.sse_per_bit_q16());
    assert!(l444.sse_per_bit_q16() < base.sse_per_bit_q16());
    assert_eq!(
        base.for_chroma(160, 1, 1).scale_q16,
        base.scale_q16 * 160 / 100
    );
    assert_eq!(
        base.for_chroma(160, 1, 0).scale_q16,
        base.scale_q16 * 130 / 100
    );
    assert_eq!(
        base.for_chroma(160, 0, 0).scale_q16,
        base.scale_q16 * 115 / 100
    );
    assert_eq!(
        base.for_chroma(101, 0, 0).scale_q16,
        base.scale_q16 * 401 / 400
    );
    assert_ne!(base.for_chroma(101, 0, 0).scale_q16, base.scale_q16);
    assert_eq!(
        base.for_chroma(101, 1, 0).scale_q16,
        base.scale_q16 * 402 / 400
    );
    assert_eq!(
        base.plane_coefficient_q8(0, 8, 60, (1, 1)),
        base.coefficient_q8(8)
    );
    assert_eq!(
        base.plane_coefficient_q8(1, 8, 60, (1, 1)),
        l420.coefficient_q8(8)
    );
    assert_eq!(
        base.plane_coefficient_q8(2, 8, 60, (0, 0)),
        l444.coefficient_q8(8)
    );
    let tiny = Lambda {
        scale_q16: 1,
        step_sq_q12: base.step_sq_q12,
    };
    assert_eq!(tiny.for_chroma(25, 1, 1).scale_q16, 1);
}

#[test]
fn qp_adaptive_chroma_lambda_and_joint_sse_weighting() {
    let base = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
    for q8 in [48, 80, 112, 160, 208] {
        assert_eq!(base.for_chroma_at_q8(100, 1, 1, q8), base);
        assert_eq!(
            base.for_chroma_at_q8(130, 1, 1, q8),
            base.for_chroma(130, 1, 1)
        );
    }
    assert_eq!(
        base.for_chroma_at_q8(58, 1, 1, 112),
        base.for_chroma(58, 1, 1)
    );
    let low_q = base.for_chroma_at_q8(58, 1, 1, 64);
    let mid_q = base.for_chroma_at_q8(58, 1, 1, 112);
    let high_q = base.for_chroma_at_q8(58, 1, 1, 192);
    assert!(low_q.scale_q16 > mid_q.scale_q16);
    assert!(mid_q.scale_q16 > high_q.scale_q16);
    assert!(low_q.scale_q16 < base.scale_q16);
    assert!(high_q.scale_q16 >= base.for_chroma(25, 1, 1).scale_q16);
    assert_eq!(base.weight_chroma_sse(base, 1234), 1234);
    assert_eq!(base.weight_chroma_sse(high_q, 0), 0);
    let sse = 1000u64;
    let weighted = base.weight_chroma_sse(mid_q, sse);
    let full = (u128::from(sse) * u128::from(base.scale_q16) / u128::from(mid_q.scale_q16)) as u64;
    assert!(weighted > sse && weighted < full);
    let expected = ((u128::from(sse) * u128::from(base.scale_q16 + 3 * mid_q.scale_q16)
        + u128::from(2 * mid_q.scale_q16))
        / u128::from(4 * mid_q.scale_q16)) as u64;
    assert_eq!(weighted, expected);
}

pub(crate) fn headers(
    width: u32,
    height: u32,
    bit_depth: BitDepthIdc,
    qindex: u32,
) -> (SequenceHeader, FrameHeaderCore) {
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width,
        height,
        bit_depth,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags::default(),
    })
    .unwrap();
    let view = seq.clone();
    let core = build_key_frame_header(
        &view,
        qindex,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    (seq, core)
}

/// Random levels per transform block, recorded for the rate estimate.
struct RecordedLevels {
    rng: Rng,
    max_level: u64,
    coded: Vec<(TransformBlock, Vec<i32>)>,
}

impl ResidualCoder for RecordedLevels {
    fn code(
        &mut self,
        _: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> crate::tile_writer::Result<TransformDecision> {
        let (log2_w, log2_h) = adjusted_log2(tx.tx_size)?;
        let rng = &mut self.rng;
        let density = 1 + rng.below(8);
        let levels: Vec<i32> = (0..1usize << (log2_w + log2_h))
            .map(|pos| {
                if rng.below(16) >= density && pos > 2 {
                    return 0;
                }
                let magnitude = if rng.below(6) == 0 {
                    1 + rng.below(self.max_level)
                } else {
                    1 + rng.below(3)
                } as i32;
                if rng.below(2) == 0 {
                    magnitude
                } else {
                    -magnitude
                }
            })
            .collect();
        self.coded.push((*tx, levels.clone()));
        Ok(TransformDecision {
            tx_type: TxType::DctDct,
            ist: tx.ist,
            cctx: 0,
            levels,
        })
    }
}

/// The 64x64 frame of one `DC_PRED` leaf: the tile writer's bit count and the estimate.
fn leaf_frame_rates(bit_depth: BitDepthIdc, qindex: u32, seed: u64) -> (f64, f64) {
    let (seq, core) = headers(64, 64, bit_depth, qindex);
    let mut writer = KeyFrameTileWriter::new(&seq, &core, &refs_for(&seq), 0).unwrap();
    let mut coder = RecordedLevels {
        rng: Rng(seed | 1),
        max_level: 1 + seed % 300,
        coded: Vec::new(),
    };
    let tree = PartitionTree::Leaf(LeafChoice::DC);
    writer
        .write_superblock(
            &SuperblockDecision {
                tree,
                segment: None,
                bru_mode: None,
            },
            &mut coder,
        )
        .unwrap();
    let (tile, _) = writer.finish().unwrap();

    let mut syntax = IntraTileSyntax::new(&seq, &core, &refs_for(&seq), 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let options = syntax.partition_options(root).unwrap();
    assert!(options.implied().is_none() && options.allows(Partition::None));
    assert!(PARTITIONS.iter().filter(|&&p| options.allows(p)).count() > 1);
    let leaf = syntax.leaf(root).unwrap();
    assert!(leaf.has_chroma());
    let sink = &mut RateSink::adapting();
    syntax.write_partition(root, Partition::None, sink).unwrap();
    let mut bits = sink.bits;
    bits += symbol_cost(syntax.y_mode_set_cdf().unwrap(), 0);
    bits += symbol_cost(syntax.y_mode_index_cdf(&leaf).unwrap(), 0);
    bits += symbol_cost(syntax.uv_mode_cdf(false).unwrap(), 0);
    let mut eob_u = false;
    for (tx, levels) in &coder.coded {
        let has_u = tx.plane == 2 && eob_u;
        bits += block_rate(&mut syntax, sink, tx, levels, has_u, None).unwrap();
        if tx.plane == 1 {
            eob_u = levels.iter().any(|&level| level != 0);
        }
    }
    (tile.len() as f64 * 8.0, bits_f64(bits))
}

#[test]
fn coefficient_rates_match_the_tile_writer() {
    let mut worst: f64 = 0.0;
    for seed in 1..=12u64 {
        for (bit_depth, qindex) in [(BitDepthIdc::Eight, 60), (BitDepthIdc::Ten, 180)] {
            let (actual, estimate) = leaf_frame_rates(bit_depth, qindex, seed);
            let error = estimate - actual;
            worst = worst.max(error.abs() / actual);
            assert!(
                error.abs() <= 24.0 + actual * 0.004,
                "seed {seed}: estimate {estimate} actual {actual}"
            );
        }
    }
    eprintln!("worst relative coefficient-rate error {worst:.5}");
}

#[test]
fn frozen_rates_leave_rows_unchanged_and_track_adapting_rates() {
    let (seq, core) = headers(64, 64, BitDepthIdc::Eight, 90);
    let mut syntax = IntraTileSyntax::new(&seq, &core, &refs_for(&seq), 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let leaf = syntax.leaf(root).unwrap();
    let tx = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap()[0];
    let mut coder = RecordedLevels {
        rng: Rng(9),
        max_level: 40,
        coded: Vec::new(),
    };
    let levels = coder.code(&mut syntax, &tx).unwrap().levels;
    let pristine = syntax.snapshot(root).unwrap();
    let end = crate::tile_writer::coeffs::eob(crate::test_simd_backend(), &tx, &levels).unwrap();
    let rate =
        |s: &mut _, sink: &mut _, end| block_rate(s, sink, &tx, &levels, false, end).unwrap();
    let frozen = rate(&mut syntax, &mut RateSink::frozen(), Some(end));
    assert_eq!(frozen, rate(&mut syntax, &mut RateSink::frozen(), None));
    syntax.restore(&pristine).unwrap();
    let adapting = rate(&mut syntax, &mut RateSink::adapting(), Some(end));
    assert_ne!(frozen, adapting);
    let ratio = bits_f64(frozen) / bits_f64(adapting);
    assert!(
        (0.7..1.5).contains(&ratio),
        "frozen {frozen:?} adapting {adapting:?}"
    );
}

/// Codes one random leaf at the root and returns its symbol bytes and frame.
fn code_trial(
    syntax: &mut IntraTileSyntax,
    symbols: &mut SymbolEncoder,
    root: crate::encoder_syntax::PartitionNode,
    seed: u64,
) {
    let leaf = syntax.leaf(root).unwrap();
    let blocks = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap();
    let mut coder = RecordedLevels {
        rng: Rng(seed),
        max_level: 30,
        coded: Vec::new(),
    };
    for (index, tx) in blocks.iter().enumerate() {
        let levels = coder.code(syntax, tx).unwrap().levels;
        syntax.predict(index).unwrap();
        syntax.reconstruct(index, &levels).unwrap();
        block_rate(syntax, &mut RateSink::adapting(), tx, &levels, false, None).unwrap();
    }
    symbols
        .write_symbol_u16(syntax.y_mode_set_cdf().unwrap(), Symbol::new(1))
        .unwrap();
    syntax.publish_intra_leaf(&leaf, IntraModes::DC).unwrap();
}

/// A facade at the root of a 64x64 frame, and the symbols coded with it.
fn fresh_facade() -> (
    IntraTileSyntax,
    SymbolEncoder,
    crate::encoder_syntax::PartitionNode,
) {
    let (seq, core) = headers(64, 64, BitDepthIdc::Eight, 90);
    let mut syntax = IntraTileSyntax::new(&seq, &core, &refs_for(&seq), 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let mut symbols = SymbolEncoder::new();
    symbols.write_literal(0x2b, 7).unwrap();
    (syntax, symbols, root)
}

/// The visible samples of every plane.
fn frame_samples(syntax: IntraTileSyntax) -> Vec<u16> {
    let (tile, _) = syntax.finish();
    tile.freeze().samples().concat()
}

/// A snapshot after the partition symbols restores the state after them, also
/// when the snapshot that it shares its cells with is gone and later ones have
/// taken the free buffers.
#[test]
fn snapshot_after_partition_outlives_its_start() {
    let partition = |syntax: &mut IntraTileSyntax, root| {
        let mut sink = RateSink::adapting();
        syntax
            .write_partition(root, Partition::None, &mut sink)
            .unwrap();
        sink.bits
    };
    let (mut syntax, mut symbols, root) = fresh_facade();
    let before = syntax.snapshot(root).unwrap();
    partition(&mut syntax, root);
    let after = (
        syntax.snapshot_after_partition(&before).unwrap(),
        symbols.clone(),
    );
    drop(before);
    code_trial(&mut syntax, &mut symbols, root, 3);
    let end = syntax.snapshot_since(&after.0, root).unwrap();
    assert!(syntax.snapshot_after_partition(&end).is_err());
    syntax.restore(&end).unwrap();
    syntax.restore(&after.0).unwrap();
    symbols = after.1;

    let (mut once, mut once_symbols, _) = fresh_facade();
    partition(&mut once, root);
    assert_eq!(partition(&mut syntax, root), partition(&mut once, root));
    code_trial(&mut syntax, &mut symbols, root, 5);
    code_trial(&mut once, &mut once_symbols, root, 5);
    assert_eq!(
        symbols.finish().unwrap().bytes(),
        once_symbols.finish().unwrap().bytes()
    );
    assert_eq!(frame_samples(syntax), frame_samples(once));
}

#[test]
fn snapshot_restores_the_facade() {
    let (mut syntax, mut symbols, root) = fresh_facade();
    let saved = (syntax.snapshot(root).unwrap(), symbols.clone());
    code_trial(&mut syntax, &mut symbols, root, 3);
    syntax.restore(&saved.0).unwrap();
    symbols = saved.1;
    code_trial(&mut syntax, &mut symbols, root, 5);

    let (mut once, mut once_symbols, _) = fresh_facade();
    code_trial(&mut once, &mut once_symbols, root, 5);
    assert_eq!(
        symbols.finish().unwrap().bytes(),
        once_symbols.finish().unwrap().bytes()
    );
    assert_eq!(frame_samples(syntax), frame_samples(once));
}

#[path = "partition_tests.rs"]
mod partition_tests;

/// `scaled` multiplies by a power of two, exactly at whole octaves and
/// within 0.6% between them, and grows with its argument.
#[test]
fn lambda_scaling_follows_powers_of_two() {
    let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
    let rate = |l: Lambda| l.sse_per_bit_q16();
    assert_eq!(lambda.scaled(0), lambda);
    assert!(rate(lambda.scaled(512)).abs_diff(rate(lambda) * 4) <= 4);
    assert!(rate(lambda.scaled(-256)).abs_diff(rate(lambda) / 2) <= 1);
    let half = rate(lambda.scaled(128)) as f64 / rate(lambda) as f64;
    assert!((half - core::f64::consts::SQRT_2).abs() < 0.006, "{half}");
    let mut last = 0;
    for log2 in (-700..700).step_by(7) {
        let next = rate(lambda.scaled(log2));
        assert!(next >= last, "{log2}");
        last = next;
    }
}

/// The level-pass symbols of the reference per-position walk: each position
/// asks the facade for its row in turn, as the writer did before the walk
/// moved into the facade.
fn per_position_symbols(
    syntax: &mut IntraTileSyntax,
    tx: &TransformBlock,
    grid: &mut crate::encoder_syntax::CoeffLevels,
    (levels, width, eob): (&[i32], usize, usize),
) -> Vec<(Vec<u16>, usize)> {
    use splot_core::coefficient::{LF_NUM_BASE_LEVELS, NUM_BASE_LEVELS};
    let (log2_w, height) = (width.trailing_zeros(), levels.len() / width);
    let scan = grid.scan();
    let mut out = Vec::new();
    for c in (0..eob).rev() {
        let pos = usize::from(scan[c]);
        let (row, col) = (pos >> log2_w, pos & (width - 1));
        let is_lf = grid.is_low_frequency(row, col, tx.plane);
        let shift = u32::from(grid.hides(c));
        let (level, _) = grid.split(c, levels[pos].unsigned_abs() >> shift, is_lf, tx.plane);
        let base_levels = if is_lf {
            LF_NUM_BASE_LEVELS
        } else {
            NUM_BASE_LEVELS
        };
        let base = level.min(base_levels + 1);
        if c == eob - 1 {
            let cdf = syntax
                .coeff_base_eob_cdf(tx.plane, tx.tx_size, c, (log2_w, height), is_lf)
                .unwrap();
            out.push((cdf.to_vec(), base as usize - 1));
        } else {
            let cdf = syntax
                .coeff_base_cdf(grid, tx.plane, tx.tx_size, (row, col, c), is_lf)
                .unwrap();
            out.push((cdf.to_vec(), base as usize));
        }
        if base > base_levels && !(is_lf && tx.plane > 0) {
            let cdf = syntax
                .coeff_br_cdf(grid, tx.plane, (row, col), is_lf)
                .unwrap();
            out.push((cdf.to_vec(), (level - base) as usize));
        }
        grid.set(row, col, level).unwrap();
        if let Some(state) = grid.tcq_state() {
            grid.set_tcq_state(crate::encoder_syntax::tcq_next_state(state, level));
        }
    }
    out
}

/// The facade's one-call level pass sends the rows and values of the
/// per-position walk, for random asymmetric levels of every transform size,
/// several types and every plane, with and without hidden parity and TCQ.
#[test]
fn the_level_walk_matches_the_per_position_walk() {
    use crate::encoder_syntax::CoeffLevels;
    let (seq, core) = headers(64, 64, BitDepthIdc::Ten, 120);
    let mut syntax = IntraTileSyntax::new(&seq, &core, &refs_for(&seq), 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let leaf = syntax.leaf(root).unwrap();
    let planned = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap()[0];
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut checked = 0;
    for tx_size in 0..19 {
        let Ok((log2_w, log2_h)) = adjusted_log2(tx_size) else {
            continue;
        };
        let width = 1usize << log2_w;
        for (plane, tx_type) in [
            (0, TxType::DctDct),
            (0, TxType::Idtx),
            (0, TxType::VDct),
            (0, TxType::HDct),
            (0, TxType::AdstDct),
            (1, TxType::DctDct),
            (2, TxType::DctAdst),
        ] {
            for (hidden, tcq) in [(false, false), (true, false), (false, true)] {
                let tx = TransformBlock {
                    tx_type,
                    plane,
                    tx_size,
                    ..planned
                };
                let Ok(mut walked) = CoeffLevels::for_block(&tx) else {
                    continue;
                };
                let mut reference = CoeffLevels::for_block(&tx).unwrap();
                let mut levels: Vec<i32> = (0..width << log2_h)
                    .map(|pos| {
                        let keep = rng.below(5) < 2 || pos < 3;
                        let big = rng.below(4) == 0;
                        let magnitude = (1 + rng.below(if big { 40 } else { 4 })) as i32;
                        if !keep {
                            0
                        } else if (pos * 7 + 3) % 5 < 2 {
                            -magnitude
                        } else {
                            magnitude
                        }
                    })
                    .collect();
                let scan = walked.scan();
                let eob = scan
                    .iter()
                    .rposition(|&pos| levels[usize::from(pos)] != 0)
                    .map_or(0, |last| last + 1);
                assert_eq!(scan[0], 0);
                assert_eq!(
                    crate::tile_writer::coeffs::eob(crate::test_simd_backend(), &tx, &levels)
                        .unwrap(),
                    eob
                );
                for &pos in &scan[eob..] {
                    levels[usize::from(pos)] = i32::MIN;
                }
                for grid in [&mut walked, &mut reference] {
                    grid.set_hidden(hidden);
                    if tcq {
                        grid.set_tcq_state(0);
                    }
                }
                let mut symbols = Vec::new();
                syntax
                    .code_coeff_levels(&tx, &mut walked, (&levels, width, eob), |row, value| {
                        symbols.push((row.to_vec(), value));
                        Ok::<(), crate::encoder_syntax::EncoderSyntaxError>(())
                    })
                    .unwrap();
                let expected =
                    per_position_symbols(&mut syntax, &tx, &mut reference, (&levels, width, eob));
                assert_eq!(
                    symbols, expected,
                    "tx_size {tx_size} {tx_type:?} plane {plane}"
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 200, "{checked} blocks checked");
    let mut grid = CoeffLevels::for_block(&planned).unwrap();
    let levels = vec![0i32; grid.scan().len()];
    let width = 1usize << adjusted_log2(planned.tx_size).unwrap().0;
    let ignore = |_: &mut [u16], _: usize| Ok::<(), crate::encoder_syntax::EncoderSyntaxError>(());
    for (width, eob) in [(width, levels.len() + 1), (width, 1), (3, 1)] {
        assert!(
            syntax
                .code_coeff_levels(&planned, &mut grid, (&levels, width, eob), ignore)
                .is_err(),
            "width {width} eob {eob}"
        );
    }
    let short = &levels[..levels.len() - 1];
    assert!(
        syntax
            .code_coeff_levels(&planned, &mut grid, (short, width, 1), ignore)
            .is_err(),
        "a width that does not divide the levels"
    );
    let huge = vec![i32::MAX; levels.len()];
    assert!(
        syntax
            .code_coeff_levels(&planned, &mut grid, (&huge, width, 1), ignore)
            .is_err(),
        "a level out of range"
    );
}

#[test]
fn residual_estimate_saturates_concavely_and_stays_monotone() {
    let low = Lambda::from_qindex(100, BitDepth::Eight).unwrap();
    let high = Lambda::from_qindex(160, BitDepth::Eight).unwrap();
    let size = (3, 3);
    assert_eq!(low.residual_estimate(0, size), 0);
    let mut prev = 0;
    for satd in (64..=262_144).step_by(512) {
        let est_low = low.residual_estimate(satd, size);
        let est_high = high.residual_estimate(satd, size);
        assert!(
            est_low >= prev,
            "monotone in satd at {satd}: {est_low} < {prev}"
        );
        assert!(est_high >= est_low, "monotone in lambda at {satd}");
        prev = est_low;
    }
    let boundary = Lambda::from_qindex(58, BitDepth::Eight).unwrap();
    let l12 = boundary.scaled(12).residual_estimate(1024, size);
    let l13 = boundary.scaled(13).residual_estimate(1024, size);
    assert!(l13 >= l12, "octave-boundary monotonicity: {l12} -> {l13}");
    let a = low.residual_estimate(1 << 18, size);
    let b = low.residual_estimate(1 << 19, size);
    assert!(b - a < a / 4, "expected concave growth: {a} -> {b}");
}

#[test]
fn log2_q8_covers_every_argument() {
    let cases = [
        (0, 0),
        (1, 0),
        (4096, 12 << 8),
        (1 << 30, 30 << 8),
        (1 << 31, 31 << 8),
        (3 << 30, (31 << 8) + 150),
        (u32::MAX, 32 << 8),
    ];
    for (x, log2) in cases {
        assert_eq!(super::log2_q8(x), log2, "{x}");
    }
}

/// Checks `syntax.eob_policy(tx)` against frozen `code_luma_tx_type` across
/// representative EOBs covering `eob = 1`, `inter_tx_type_long_ctx` buckets,
/// and IST EOB limits.
fn assert_policy_matches_writer(syntax: &mut IntraTileSyntax, tx: &TransformBlock) {
    let policy = syntax.eob_policy(tx).unwrap();
    let (log2_w, log2_h) = adjusted_log2(tx.tx_size).unwrap();
    let max_eob = 1usize << (log2_w + log2_h);
    let mut eobs = vec![1, 2, 3, 4, 8, 9, 16, 20, 21, 32, 33, max_eob];
    eobs.retain(|&eob| eob <= max_eob);
    for eob in eobs {
        let mut sink = RateSink::frozen();
        let coded = syntax.without_cdf_journal(|s| {
            s.code_luma_tx_type(tx, eob, |cdf, value| {
                crate::tile_writer::coeffs::write_symbol(&mut sink, cdf, value)
            })
        });
        match (policy.cost_for_eob(eob), coded) {
            (Some(cost), Ok(())) => {
                assert_eq!(
                    Bits(u64::from(cost)),
                    sink.bits,
                    "tx={tx:?} eob={eob} inter={}",
                    syntax.leaf_is_inter()
                );
            }
            (None, Err(_)) => {}
            (policy_res, writer_res) => panic!(
                "mismatch for tx={tx:?} eob={eob} inter={}: policy={policy_res:?} writer={writer_res:?}",
                syntax.leaf_is_inter()
            ),
        }
    }
}

#[test]
fn eob_policy_matches_code_luma_tx_type_bit_for_bit() {
    use crate::encoder_syntax::{InterMode, InterModes, InterPrediction, IntraMode, Ist};
    use crate::headers::{InterFrameParams, build_inter_frame_header};

    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 128,
        height: 128,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            intra_ist: true,
            inter_ist: true,
            fsc: true,
            idtx_intra: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let key_core = build_key_frame_header(
        &seq,
        90,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let mut refs = refs_for(&seq);
    let key_start = refs.frame_start(&key_core).unwrap();
    let mut key_syntax =
        IntraTileSyntax::with_start(&seq, &key_core, &refs, &key_start, 0).unwrap();
    let root = key_syntax.superblock_root(0, 0);
    key_syntax.begin_superblock(root);

    let half_node = |syntax: &IntraTileSyntax, mut node| {
        for half in [Partition::Horz, Partition::Vert] {
            node = syntax.children(node, half).unwrap()[0];
        }
        node
    };
    let sub32 = half_node(&key_syntax, root);
    let sub16 = half_node(&key_syntax, sub32);
    let sub8 = half_node(&key_syntax, sub16);
    let leaf64 = key_syntax.leaf(root).unwrap();
    let leaf16 = key_syntax.leaf(sub16).unwrap();
    let leaf8 = key_syntax.leaf(sub8).unwrap();

    for (leaf, y_mode) in [
        (leaf8, IntraMode::Dc),
        (leaf8, IntraMode::Paeth),
        (leaf16, IntraMode::Vertical),
        (leaf64, IntraMode::Dc),
    ] {
        let blocks = key_syntax
            .plan_leaf(
                &leaf,
                IntraModes {
                    y_mode,
                    ..IntraModes::DC
                },
            )
            .unwrap();
        let luma = blocks[0];
        for &tx_type in &[
            TxType::DctDct,
            TxType::AdstAdst,
            TxType::DctAdst,
            TxType::Idtx,
        ] {
            for &ist in &[
                Ist::OFF,
                Ist {
                    sec_tx_type: 2,
                    set: 1,
                },
            ] {
                let tx = TransformBlock {
                    tx_type,
                    ist,
                    ..luma
                };
                if key_syntax
                    .allowed_luma_tx_types(&luma)
                    .unwrap()
                    .contains(&tx_type)
                {
                    assert_policy_matches_writer(&mut key_syntax, &tx);
                }
            }
        }
        for tx in blocks.iter().skip(1) {
            assert_eq!(
                key_syntax.eob_policy(tx).unwrap(),
                super::coeff_rate::EobPolicy::UNCONSTRAINED
            );
        }
    }

    let fsc_blocks = key_syntax
        .plan_leaf(
            &leaf16,
            IntraModes {
                fsc: true,
                ..IntraModes::DC
            },
        )
        .unwrap();
    assert!(key_syntax.uses_fsc(&fsc_blocks[0]));
    assert_eq!(
        key_syntax.eob_policy(&fsc_blocks[0]).unwrap(),
        super::coeff_rate::EobPolicy::UNCONSTRAINED
    );

    let (recon, tile_end) = key_syntax.finish();
    let settled = refs
        .settled(
            key_core,
            crate::encoder_syntax::SharedRecon::new(recon.freeze()),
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
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    let mut inter_syntax = IntraTileSyntax::new(&seq, &inter_core.core, &refs, 0).unwrap();
    let inter_root = inter_syntax.superblock_root(0, 0);
    inter_syntax.begin_superblock(inter_root);
    let pred = InterPrediction::Single(InterModes {
        ref_frame: 0,
        mode: InterMode::Global,
        drl: 0,
        mv: crate::encoder_syntax::MotionVector::default(),
        filter: splot_recon::InterpolationFilter::EightTap,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    });
    let inter_64x32 = inter_syntax.children(inter_root, Partition::Horz).unwrap()[0];
    let inter_64x16_node = inter_syntax.children(inter_64x32, Partition::Horz).unwrap()[0];
    let inter_32x64 = inter_syntax.children(inter_root, Partition::Vert).unwrap()[0];
    let inter_16x64_node = inter_syntax.children(inter_32x64, Partition::Vert).unwrap()[0];
    let inter32_node = half_node(&inter_syntax, inter_root);
    let inter16_node = half_node(&inter_syntax, inter32_node);
    let inter8_node = half_node(&inter_syntax, inter16_node);
    let inter_rect_node = inter_syntax
        .children(inter32_node, Partition::Horz)
        .unwrap()[0];
    for node in [
        inter_64x16_node,
        inter_16x64_node,
        inter32_node,
        inter_rect_node,
        inter16_node,
        inter8_node,
    ] {
        let leaf = inter_syntax.leaf(node).unwrap();
        let blocks = inter_syntax.plan_inter_leaf(&leaf, pred).unwrap();
        let luma = blocks[0];
        let allowed = inter_syntax.allowed_luma_tx_types(&luma).unwrap();
        for &tx_type in &*allowed {
            let candidate = TransformBlock { tx_type, ..luma };
            if inter_syntax.uses_fsc(&candidate) {
                assert_eq!(
                    inter_syntax.eob_policy(&candidate).unwrap(),
                    super::coeff_rate::EobPolicy::UNCONSTRAINED
                );
                continue;
            }
            for &ist in &[
                Ist::OFF,
                Ist {
                    sec_tx_type: 1,
                    set: 0,
                },
            ] {
                let tx = TransformBlock { ist, ..candidate };
                assert_policy_matches_writer(&mut inter_syntax, &tx);
            }
        }
    }
}

/// Checks `EobPolicy::min_cost` against exhaustive enumeration across `32x4` (`hi=99`, row 2
/// tail hits `diag=33 > max_diag`), `32x32` (`hi=1000`, row 30 tail hits `diag=61 > max_diag`),
/// and `4x32` with and without IST constraints.
#[test]
fn eob_policy_min_cost_matches_exhaustive_inter_minimum() {
    use super::coeff_rate::EobPolicy;

    let cases = [
        (5u32, 32usize, 99usize),
        (5u32, 60usize, 1000usize),
        (2u32, 32usize, 128usize),
    ];
    for (tx_width_log2, max_diag, max_hi) in cases {
        for (ist_min_eob, ist_max_eob, ist_required) in
            [(usize::MAX, 0, false), (4, 32, false), (4, 32, true)]
        {
            for eob_1_allowed in [false, true] {
                let policy = EobPolicy {
                    eob_1_allowed,
                    type_cost_eob1: 310,
                    type_cost_gt1: [500, 420, 120],
                    tx_width_log2,
                    max_diag,
                    is_inter_luma: true,
                    ist_cost: 90,
                    ist_min_eob,
                    ist_max_eob,
                    ist_required,
                };
                for hi in [1, 2, 3, 4, 32, 33, 64, 65, 99, 128, 993, 1000]
                    .into_iter()
                    .filter(|&h| h <= max_hi)
                {
                    let expected = (1..=hi).filter_map(|k| policy.cost_for_eob(k)).min();
                    assert_eq!(
                        policy.min_cost(hi),
                        expected,
                        "w_log2={tx_width_log2} max_diag={max_diag} hi={hi} ist=({ist_min_eob},{ist_max_eob},{ist_required})"
                    );
                }
            }
        }
    }
}

#[test]
fn cdf_coeff_rates_models_asymmetric_signs_and_v_eob_u() {
    use super::coeff_rate::{CdfCoeffRates, EobPolicy, RowCaches};
    use crate::encoder_syntax::CoeffLevels;
    use crate::kernels::rdoq::{BIT, CoeffRates as _, LevelContext, RdoqBlock};

    let (seq, core) = headers(64, 64, BitDepthIdc::Eight, 90);
    let mut syntax = IntraTileSyntax::new(&seq, &core, &refs_for(&seq), 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let leaf = syntax.leaf(root).unwrap();
    let blocks = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap();
    let luma = TransformBlock {
        tx_type: TxType::HDct,
        ..blocks[0]
    };

    if let Some(cdf) = syntax.sign_cdf_origin(&luma).unwrap() {
        cdf[0] = 28_000;
    }

    let levels = CoeffLevels::for_block(&luma).unwrap();
    let mut rows = RowCaches::default();
    let custom_policy = EobPolicy {
        eob_1_allowed: false,
        type_cost_eob1: 0,
        type_cost_gt1: [512; 3],
        ..EobPolicy::UNCONSTRAINED
    };
    let mut rates =
        CdfCoeffRates::new(&mut syntax, &luma, &mut rows).with_eob_policy(custom_policy);
    assert_eq!(rates.eob_policy(), custom_policy);

    let dc_pos = rates.dc_sign_for(false);
    let dc_neg = rates.dc_sign_for(true);
    assert!(dc_pos < dc_neg, "skewed DC CDF: +={dc_pos} -={dc_neg}");

    let dc_ctx = LevelContext {
        levels: &levels,
        c: 0,
        row: 0,
        col: 0,
        is_lf: true,
        is_last: false,
        base_class: 0,
        br_class: 0,
    };
    assert_eq!(rates.sign(&dc_ctx), (dc_pos + dc_neg) / 2);
    assert_eq!(rates.sign_for(&dc_ctx, false), dc_pos);
    assert_eq!(rates.sign_for(&dc_ctx, true), dc_neg);

    let axis_ctx = LevelContext {
        c: 1,
        row: 1,
        col: 0,
        ..dc_ctx
    };
    assert_eq!(rates.sign_for(&axis_ctx, false), dc_pos);
    assert_eq!(rates.sign_for(&axis_ctx, true), dc_neg);

    let interior_ctx = LevelContext {
        c: 2,
        row: 1,
        col: 1,
        ..dc_ctx
    };
    assert_eq!(rates.sign_for(&interior_ctx, false), BIT);
    assert_eq!(rates.sign_for(&interior_ctx, true), BIT);
    drop(rates);

    let v_tx = *blocks.last().unwrap();
    assert_eq!(v_tx.plane, 2);
    let v_block = RdoqBlock {
        dc_q2: 320,
        ac_q2: 320,
        dq_denom: 2,
        bit_depth: BitDepth::Eight,
        log2_width: 4,
        log2_height: 4,
        plane: 2,
        tx_type: v_tx.tx_type,
        qm: None,
        freq_weight_alpha: 0,
    };
    let expected_false = symbol_cost_n::<2>(syntax.txb_skip_cdf(&v_tx, false).unwrap(), 1).0 as u32;
    let expected_true = symbol_cost_n::<2>(syntax.txb_skip_cdf(&v_tx, true).unwrap(), 1).0 as u32;
    assert_ne!(expected_false, expected_true);

    let mut v_rows = RowCaches::default();
    let skip_false = CdfCoeffRates::new(&mut syntax, &v_tx, &mut v_rows)
        .with_eob_u(false)
        .eob(&v_block, 0);
    let skip_true = CdfCoeffRates::new(&mut syntax, &v_tx, &mut v_rows)
        .with_eob_u(true)
        .eob(&v_block, 0);
    let skip_false_again = CdfCoeffRates::new(&mut syntax, &v_tx, &mut v_rows).eob(&v_block, 0);
    assert_eq!(skip_false, expected_false);
    assert_eq!(skip_true, expected_true);
    assert_eq!(skip_false_again, expected_false);
}

#[test]
fn inter_tx_type_costs_matches_primary_cost_and_invalidates() {
    use crate::PixelFormat;
    use crate::encoder_syntax::{
        InterMode, InterModes, InterPrediction, IntraTileSyntax, Partition, ReconFrame,
        SharedRecon, TransformBlock, TxType,
    };
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, InterFrameParams,
        KeyFrameTxParams, build_encoder_sequence_header, build_inter_frame_header,
        build_key_frame_header,
    };
    use crate::rd::coeff_rate::RowCaches;
    use crate::test_support::refs_for;
    use crate::tile_writer::coeffs::write_symbol;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
    use splot_recon::InterpolationFilter;

    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags::default(),
    })
    .unwrap();
    let mut refs = refs_for(&seq);
    let key = build_key_frame_header(
        &seq,
        120,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let key_start = refs.frame_start(&key).unwrap();
    let key_syntax = IntraTileSyntax::with_start(&seq, &key, &refs, &key_start, 0).unwrap();
    let (_, tile_end) = key_syntax.finish();
    let recon = ReconFrame::of_words(
        BitDepth::Eight,
        PixelFormat::Yuv420,
        64,
        [vec![128; 64 * 64], vec![128; 32 * 32], vec![128; 32 * 32]],
    );
    let settled = refs
        .settled(key, SharedRecon::new(recon), &key_start, &[tile_end], &[])
        .unwrap();
    refs.store(settled, Default::default()).unwrap();
    let inter = build_inter_frame_header(
        &seq,
        refs.header_view(),
        &InterFrameParams {
            base_q_idx: 120,
            order_hint: 1,
            refresh_frame_flags: 1 << 1,
            show_frame: true,
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    let mut syntax = IntraTileSyntax::new(&seq, &inter.core, &refs, 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let mut node = root;
    for part in [
        Partition::Horz,
        Partition::Vert,
        Partition::Horz,
        Partition::Vert,
        Partition::Horz,
        Partition::Vert,
    ] {
        node = syntax.children(node, part).unwrap()[0];
    }
    let leaf = syntax.leaf(node).unwrap();
    let pred = InterPrediction::Single(InterModes {
        ref_frame: 0,
        mode: InterMode::Global,
        drl: 0,
        mv: crate::encoder_syntax::MotionVector::default(),
        filter: InterpolationFilter::EightTap,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    });
    let tx = syntax.plan_inter_leaf(&leaf, pred).unwrap()[0];
    let mut caches = RowCaches::default();
    let cached = syntax.cached_inter_tx_type_costs(&tx, &mut caches).unwrap();
    assert!(caches.inter_tx_costs.is_some());
    let allowed = syntax.allowed_luma_tx_types(&tx).unwrap();
    for (ctx, probe) in [(0usize, 3usize), (1, 2), (2, 64)] {
        for &tx_type in &*allowed {
            let cand = TransformBlock { tx_type, ..tx };
            let mut sink = RateSink::frozen();
            syntax
                .code_luma_tx_type(&cand, probe, |cdf, value| {
                    write_symbol(&mut sink, cdf, value)
                })
                .unwrap();
            assert_eq!(
                u64::from(cached[ctx][tx_type as usize]),
                sink.bits.0,
                "ctx={ctx} tx_type={tx_type:?}"
            );
        }
        assert!(cached[ctx][TxType::DctDct as usize] != u32::MAX);
    }
    let cached_again = syntax.cached_inter_tx_type_costs(&tx, &mut caches).unwrap();
    assert_eq!(cached, cached_again);
    caches.invalidate();
    assert!(caches.inter_tx_costs.is_none());
}
