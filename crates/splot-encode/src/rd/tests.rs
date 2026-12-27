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

fn headers(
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
fn v_plane_coeff_rates_respect_eob_u_nonzero() {
    use super::coeff_rate::{CdfCoeffRates, RowCaches};
    use crate::kernels::rdoq::{CoeffRates, RdoqBlock};

    let (seq, core) = headers(64, 64, BitDepthIdc::Eight, 90);
    let mut syntax = IntraTileSyntax::new(&seq, &core, &refs_for(&seq), 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let leaf = syntax.leaf(root).unwrap();
    let blocks = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap();
    let v_tx = blocks
        .into_iter()
        .find(|tx| tx.plane == 2)
        .expect("4:2:0 leaf has a V block");
    let (log2_width, log2_height) = crate::encoder_syntax::tx_log2(v_tx.tx_size).unwrap();
    let rdoq_block = RdoqBlock {
        dc_q2: 32,
        ac_q2: 32,
        dq_denom: 1,
        bit_depth: BitDepth::Eight,
        log2_width: log2_width.min(5),
        log2_height: log2_height.min(5),
        plane: v_tx.plane,
        tx_type: v_tx.tx_type,
        qm: None,
    };
    let mut rows = RowCaches::default();
    let mut costs = [0u32; 2];
    for (slot, eob_u_nonzero) in [false, true].into_iter().enumerate() {
        let expected = block_rate(
            &mut syntax,
            &mut RateSink::frozen(),
            &v_tx,
            &[],
            eob_u_nonzero,
            Some(0),
        )
        .unwrap()
        .0 as u32;
        let mut rates = CdfCoeffRates::new(&mut syntax, &v_tx, &mut rows, eob_u_nonzero);
        let got = rates.eob(&rdoq_block, 0);
        assert_eq!(got, expected, "eob_u_nonzero={eob_u_nonzero}");
        costs[slot] = got;
    }
    assert_ne!(
        costs[0], costs[1],
        "V-plane all_zero contexts must differ by EobU != 0"
    );
}
