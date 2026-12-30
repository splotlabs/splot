// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::encoder_syntax::{
    CoeffLevels, IntraTileSyntax, TCQ_STATES as STATES, TransformBlock, TxType, recon_params,
    tcq_index, tcq_next_state, tcq_quantizer, type_scan,
};
use crate::headers::{
    EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
    build_encoder_sequence_header, build_key_frame_header,
};
use proptest::prelude::*;
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
use splot_recon::{BitDepth, PlaneId, QuantizerDeltas, dequant_coefficient};

use super::super::rdoq::{BIT, CoeffRates, LevelContext, base_levels, golomb_bits};
use super::{
    Branches, COST_LIMIT, FIRST, MAX_DIST, MAX_LAMBDA, QUANTIZERS, RdoqBlock, SECOND, TcqScratch,
    UNREACHED, candidates, step_scalar, step_simd, tcq,
};
use crate::rd::{
    Bits,
    coeff_rate::{CdfCoeffRates, RowCaches},
};
use crate::test_support::refs_for;

fn branches() -> impl Strategy<Value = ([i64; STATES], Branches, u32)> {
    let cost = prop_oneof![
        1 => UNREACHED - COST_LIMIT..=UNREACHED + COST_LIMIT,
        6 => -COST_LIMIT..=COST_LIMIT,
        2 => 0i64..1 << 30,
    ];
    let level = -(MAX_DIST as i64) << 16..=(MAX_DIST as i64) << 16;
    (
        proptest::array::uniform8(cost),
        proptest::array::uniform4(level),
        proptest::array::uniform3(proptest::array::uniform8(0u32..1 << 16)),
        0..=MAX_LAMBDA as u32,
    )
        .prop_map(|(prev, levels, rate, lambda)| (prev, Branches { levels, rate }, lambda))
}

proptest! {
    /// The SIMD survivor step equals its scalar twin over asymmetric inputs.
    #[test]
    fn simd_step_matches_scalar((prev, b, lambda) in branches()) {
        prop_assert_eq!(
            step_simd(crate::simd_backend(), &prev, &b, lambda),
            step_scalar(&prev, &b, lambda)
        );
    }

    /// A next state is reached when one of its predecessors is.
    #[test]
    fn reached_paths_never_become_unreached((prev, b, lambda) in branches()) {
        let reached = |cost: i64| cost < UNREACHED / 2;
        let (next, _) = step_simd(crate::simd_backend(), &prev, &b, lambda);
        for t in 0..STATES {
            let from = [FIRST[t], SECOND[t]].iter().any(|&lane| reached(prev[lane % STATES]));
            prop_assert_eq!(reached(next[t]), from);
        }
    }
}

/// Publication check: the survivor lanes, the per-state quantizer, and the
/// reconstruction index the trellis assumes are the decoder's.
#[test]
fn trellis_assumptions_are_the_decoder_rules() {
    for state in 0..STATES {
        for parity in 0..2 {
            let lane = parity * STATES + state;
            let next = tcq_next_state(state, parity as u32);
            assert!(
                FIRST[next] == lane || SECOND[next] == lane,
                "{state} {parity}"
            );
        }
        assert_eq!(usize::from(QUANTIZERS[state]), tcq_quantizer(state));
        for quant in 0..300 {
            let expected = if quant == 0 {
                0
            } else {
                2 * quant - tcq_quantizer(state) as u32
            };
            assert_eq!(tcq_index(state, quant).unwrap(), expected);
        }
    }
    let lanes: std::collections::BTreeSet<usize> = FIRST.iter().chain(&SECOND).copied().collect();
    assert_eq!(lanes.len(), 2 * STATES);
}

/// The scan of class 2D visits complete anti-diagonals in order.
#[test]
fn scans_of_class_2d_follow_the_diagonals() {
    for (log2_w, log2_h) in (2..=5).flat_map(|w| (2..=5).map(move |h| (w, h))) {
        let scan = type_scan(1 << log2_w, 1 << log2_h, TxType::DctDct).unwrap();
        let diagonals = scan
            .iter()
            .map(|&pos| (pos >> log2_w) + (pos & ((1 << log2_w) - 1)));
        assert!(diagonals.is_sorted(), "{log2_w} {log2_h}");
    }
}

/// Deterministic tie-breaking, unreached-lane, permutation, and largest-lambda
/// parity between [`step_simd`] and [`step_scalar`].
#[test]
fn simd_step_matches_scalar_on_ties_and_extremes() {
    let cases = [
        (
            [100; STATES],
            Branches {
                levels: [0; 4],
                rate: [[5; STATES]; 3],
            },
            300,
        ),
        (
            [0, 1, 2, 3, 4, 5, 6, 7],
            Branches {
                levels: [655_360, 327_680, -655_360, -327_680],
                rate: [
                    [3, 9, 1, 7, 4, 2, 8, 6],
                    [9, 3, 1, 2, 8, 4, 7, 6],
                    [5, 6, 7, 8, 1, 2, 3, 4],
                ],
            },
            1024,
        ),
        (
            [
                UNREACHED,
                COST_LIMIT,
                COST_LIMIT - 5,
                UNREACHED - COST_LIMIT,
                0,
                -COST_LIMIT,
                UNREACHED + COST_LIMIT,
                COST_LIMIT - 1,
            ],
            Branches {
                levels: [(MAX_DIST as i64) << 16, 256, 2, -(MAX_DIST as i64) << 16],
                rate: [
                    [10, 20, 30, 40, 50, 60, 70, 80],
                    [10, 20, 30, 40, 50, 60, 70, 80],
                    [5, 15, 25, 35, 45, 55, 65, 75],
                ],
            },
            1 << 20,
        ),
        (
            [10, 20, 30, 40, 50, 60, 70, 80],
            Branches {
                levels: [1, 2, -1, -2],
                rate: [
                    [1, 2, 3, 4, 5, 6, 7, 8],
                    [2, 1, 4, 3, 6, 5, 8, 7],
                    [4, 3, 2, 1, 8, 7, 6, 5],
                ],
            },
            u32::MAX,
        ),
    ];
    for (prev, b, lambda) in cases {
        assert_eq!(
            step_simd(crate::simd_backend(), &prev, &b, lambda),
            step_scalar(&prev, &b, lambda),
        );
    }
}

/// A key frame with TCQ: the rows the rates read, and its blocks.
fn tcq_syntax(bit_depth: BitDepthIdc) -> IntraTileSyntax {
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            tcq: true,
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
            allow_tcq: true,
            ..KeyFrameTxParams::default()
        },
        &FrameTiles::default(),
    )
    .unwrap();
    IntraTileSyntax::new(&seq, &core, &refs_for(&seq), 0).unwrap()
}

const fn tx(plane: usize, tx_size: usize, tx_type: TxType) -> TransformBlock {
    TransformBlock {
        tx_type,
        plane,
        x: 0,
        y: 0,
        tx_size,
        fills_block: true,
        ist: crate::encoder_syntax::Ist::OFF,
        cctx: 0,
    }
}

/// `dqDenom` takes `+1` for TCQ levels only: luma blocks of class 2D.
#[test]
fn tcq_doubles_dq_denom_for_luma_2d_only() {
    let syntax = tcq_syntax(BitDepthIdc::Eight);
    for (tx_size, log2) in [(0, 2), (1, 3), (2, 4), (3, 5), (4, 6)] {
        let mut blocks = vec![
            tx(0, tx_size, TxType::DctDct),
            tx(1, tx_size, TxType::DctDct),
            tx(2, tx_size, TxType::DctDct),
        ];
        if log2 <= 4 {
            blocks.extend([tx(0, tx_size, TxType::Idtx), tx(0, tx_size, TxType::VDct)]);
        }
        for block in blocks {
            let plane = [PlaneId::Y, PlaneId::U, PlaneId::V][block.plane];
            let doubled = block.plane == 0 && block.tx_type != TxType::VDct;
            assert_eq!(syntax.uses_tcq(&block), doubled, "{block:?}");
            let params = |tcq| {
                recon_params(
                    90,
                    plane,
                    (log2, log2),
                    (block.tx_type, tcq, false),
                    (BitDepth::Eight, None, syntax.quantizer_deltas()),
                )
                .unwrap()
                .0
                .dq_denom
            };
            let coded = params(syntax.uses_tcq(&block));
            assert_eq!(coded, params(false) << u32::from(doubled), "{block:?}");
        }
    }
}

/// The cost a path of coded `levels` has under `rates`, walked as the
/// writer codes it: distortion of the TCQ reconstruction plus the rates.
fn path_cost(
    rates: &mut impl CoeffRates,
    b: &RdoqBlock<'_>,
    coeffs: &[i32],
    levels: &[i32],
    lambda: u64,
) -> u64 {
    let mut grid = CoeffLevels::new(1 << b.log2_width, 1 << b.log2_height, b.tx_type).unwrap();
    let scan = grid.scan();
    let eob = scan
        .iter()
        .rposition(|&pos| levels[usize::from(pos)] != 0)
        .map_or(0, |last| last + 1);
    let mut cost = 0u64;
    for &pos in &scan[eob..] {
        cost += u64::from(coeffs[usize::from(pos)].unsigned_abs()).pow(2) << 16;
    }
    let mut rate = u64::from(rates.eob(b, eob));
    let (mut state, mut hr) = (0, 0u32);
    grid.set_tcq_state(0);
    for c in (0..eob).rev() {
        let pos = usize::from(scan[c]);
        let (row, col) = (pos >> b.log2_width, pos & ((1 << b.log2_width) - 1));
        let is_lf = grid.is_low_frequency(row, col, 0);
        let quant = levels[pos].unsigned_abs();
        let index = tcq_index(state, quant).unwrap();
        let q2 = b.q2(pos);
        let dq = dequant_coefficient(
            levels[pos].signum() * index as i32,
            q2,
            b.dq_denom,
            b.bit_depth,
        );
        cost += (i64::from(coeffs[pos]) - i64::from(dq))
            .unsigned_abs()
            .pow(2)
            << 16;
        let (level, remainder) = grid.split(c, quant, is_lf, 0);
        let ctx = LevelContext {
            levels: &grid,
            c,
            row,
            col,
            is_lf,
            is_last: c + 1 == eob,
            base_class: 0,
            br_class: 0,
        };
        let base = level.min(base_levels(is_lf) + 1);
        rate += u64::from(rates.base(&ctx)[base as usize]);
        if base > base_levels(is_lf) {
            rate += u64::from(rates.br(&ctx)[(level - base) as usize]);
        }
        if quant > 0 {
            rate += u64::from(if grid.sign_has_cdf(row, col, 0) {
                rates.sign(&ctx)
            } else {
                BIT
            });
        }
        if let Some(x) = remainder {
            rate += u64::from(golomb_bits(x, hr));
            hr = (x + hr) >> 1;
        }
        grid.set(row, col, level).unwrap();
        state = tcq_next_state(state, level);
        grid.set_tcq_state(state);
    }
    cost + lambda * rate
}

/// Visits every path from scan index `c` down in `state` over the candidates `cand`.
fn walk(
    c: usize,
    state: usize,
    cand: &[super::Candidates],
    scan: &[u16],
    levels: &mut [i32],
    coeffs: &[i32],
    visit: &mut dyn FnMut(&[i32]),
) {
    let pos = usize::from(scan[c]);
    let (quants, deltas) = cand[c];
    let first = tcq_quantizer(state) << 1;
    let slots = [first, first + 1].map(|level| (quants[level], deltas[level]));
    let last = levels.iter().all(|&l| l == 0);
    for (quant, _) in [(0, 0)].into_iter().filter(|_| !last).chain(
        slots
            .into_iter()
            .filter(|&(q, delta)| q > 0 && (!last || delta < 0)),
    ) {
        levels[pos] = if coeffs[pos] < 0 {
            -(quant as i32)
        } else {
            quant as i32
        };
        if c == 0 {
            visit(levels);
        } else {
            walk(
                c - 1,
                tcq_next_state(state, quant),
                cand,
                scan,
                levels,
                coeffs,
                visit,
            );
        }
        levels[pos] = 0;
    }
}

/// The cheapest path over the trellis candidates, by enumeration: the last
/// level is one whose distortion beats zero.
fn brute_force(
    rates: &mut impl CoeffRates,
    b: &RdoqBlock<'_>,
    coeffs: &[i32],
    end: usize,
    lambda: u64,
) -> u64 {
    let scan = CoeffLevels::new(1 << b.log2_width, 1 << b.log2_height, b.tx_type)
        .unwrap()
        .scan();
    let cand: Vec<_> = (0..end)
        .map(|c| candidates(b, usize::from(scan[c]), coeffs[usize::from(scan[c])]))
        .collect();
    let mut best = path_cost(rates, b, coeffs, &vec![0; coeffs.len()], lambda);
    let mut levels = vec![0; coeffs.len()];
    for last in 0..end {
        walk(last, 0, &cand, scan, &mut levels, coeffs, &mut |levels| {
            best = best.min(path_cost(rates, b, coeffs, levels, lambda));
        });
    }
    best
}

fn check_trellis(
    rates: &mut impl CoeffRates,
    b: &RdoqBlock<'_>,
    coeffs: &[i32],
    levels: &[i32],
    lambda: u64,
    (eob, coded): (usize, Option<super::Coded>),
) {
    let scan = type_scan(1 << b.log2_width, 1 << b.log2_height, b.tx_type).unwrap();
    let end = scan
        .iter()
        .rposition(|&p| {
            let pos = usize::from(p);
            super::reaches_half_step(b, pos, coeffs[pos])
        })
        .map_or(0, |last| last + 1);
    assert_eq!(
        eob,
        scan.iter()
            .rposition(|&pos| levels[usize::from(pos)] != 0)
            .map_or(0, |l| l + 1)
    );
    let found = path_cost(rates, b, coeffs, levels, lambda);
    let without_rate = path_cost(rates, b, coeffs, levels, 0);
    let energy: i64 = coeffs.iter().map(|&c| i64::from(c).pow(2)).sum();
    let error = (without_rate >> 16) as i64 - energy;
    assert_eq!(
        coded,
        (end > 0).then(|| (Bits((found - without_rate) / lambda), error))
    );
    let best = brute_force(rates, b, coeffs, end, lambda);
    assert_eq!(found, best, "{coeffs:?} {levels:?}");
}

pub(in crate::kernels) fn register_trellis(bit_depth: BitDepth, residual: &[i32]) {
    use crate::kernels::timings::{
        kernel_timing::fingerprint,
        registration::{Implementation, Workload},
    };
    use splot_core::tables::conversion::{TX_HEIGHT_LOG2, TX_WIDTH_LOG2};
    use std::hint::black_box;

    let idc = match bit_depth {
        BitDepth::Eight => BitDepthIdc::Eight,
        BitDepth::Ten => BitDepthIdc::Ten,
    };
    let backend = crate::test_simd_backend();
    let matrix = std::array::from_fn::<_, 64, _>(|i| 32 + i as u8);
    for (size, name, span) in [
        (0, "zero", 0),
        (0, "dc", 1),
        (0, "short", 4),
        (0, "mixed", 8),
        (0, "matrix", 8),
        (1, "mixed", 8),
        (5, "mixed", 8),
        (6, "mixed", 8),
        (6, "matrix", 8),
        (13, "mixed", 8),
        (14, "mixed", 8),
    ] {
        let block = tx(0, size, TxType::DctDct);
        let (log2_width, log2_height) = (TX_WIDTH_LOG2[size] as u32, TX_HEIGHT_LOG2[size] as u32);
        let (w, h) = (1 << log2_width, 1 << log2_height);
        let scan = type_scan(w, h, TxType::DctDct).unwrap();
        let qm = (name == "matrix").then_some(&matrix[..w * h]);
        let b = RdoqBlock {
            dc_q2: 300,
            ac_q2: 320,
            dq_denom: 2,
            bit_depth,
            log2_width,
            log2_height,
            plane: 0,
            tx_type: TxType::DctDct,
            qm,
        };
        let mut coeffs = vec![0i32; w * h];
        for &idx in &scan[..span] {
            let i = usize::from(idx);
            coeffs[i] = if residual[i] < 0 {
                residual[i] - 64
            } else {
                residual[i] + 64
            };
        }
        let case = Workload::new(
            bit_depth,
            &format!("tcq/{w}x{h}/{name}"),
            "tcq",
            format_args!(
                r#""shape":[{w},{h}],"scan_length":{span},"matrix":{},"dc_q2":300,"ac_q2":320,"dq_denom":2,"lambda":300,"blocks_per_call":1"#,
                qm.is_some()
            ),
            || {
                fingerprint(
                    coeffs
                        .iter()
                        .copied()
                        .flat_map(i32::to_le_bytes)
                        .chain(qm.unwrap_or_default().iter().copied()),
                )
            },
        );
        case.checked(
            "simd",
            Implementation::from("encoder-tcq").production(),
            || {
                (
                    tcq_syntax(idc),
                    RowCaches::default(),
                    TcqScratch::default(),
                    vec![0i32; w * h],
                )
            },
            |(syntax, rows, scratch, levels)| {
                let mut rates = CdfCoeffRates::new(syntax, &block, rows);
                tcq(
                    backend,
                    black_box(&b),
                    black_box(&coeffs),
                    (&mut rates, scratch),
                    300,
                    levels,
                )
                .unwrap()
            },
            |_, (_, _, _, levels), result| {
                let mut syntax = tcq_syntax(idc);
                let mut rows = RowCaches::default();
                let mut rates = CdfCoeffRates::new(&mut syntax, &block, &mut rows);
                check_trellis(&mut rates, &b, &coeffs, levels, 300, result);
            },
        );
    }
}

/// The trellis finds the cheapest path over its candidates, with every rate
/// in the contexts of its own path, on blocks small enough to enumerate.
#[test]
fn trellis_is_optimal_on_small_blocks() {
    let mut seed = 0x7c9_u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut scratch = TcqScratch::default();
    for case in 0..96 {
        let (bit_depth, idc) = if case % 2 == 0 {
            (BitDepth::Eight, BitDepthIdc::Eight)
        } else {
            (BitDepth::Ten, BitDepthIdc::Ten)
        };
        let mut syntax = tcq_syntax(idc);
        let (tx_size, log2) = [(0, 2), (1, 3)][case % 3 / 2];
        let block = tx(0, tx_size, TxType::DctDct);
        let qindex = 20 + (next() % 200) as u32;
        let (params, _) = recon_params(
            qindex,
            PlaneId::Y,
            (log2, log2),
            (TxType::DctDct, true, false),
            (bit_depth, None, QuantizerDeltas::default()),
        )
        .unwrap();
        let b = RdoqBlock {
            dc_q2: params.dc_quant,
            ac_q2: params.ac_quant,
            dq_denom: params.dq_denom,
            bit_depth,
            log2_width: log2,
            log2_height: log2,
            plane: 0,
            tx_type: TxType::DctDct,
            qm: None,
        };
        let scan = CoeffLevels::new(1 << log2, 1 << log2, TxType::DctDct)
            .unwrap()
            .scan();
        let mut coeffs = vec![0i32; 1 << (2 * log2)];
        let span = 3 + case % 4;
        for &pos in &scan[..span] {
            let magnitude = (next() % u64::from(params.ac_quant * 6 / 8)) as i32;
            coeffs[usize::from(pos)] = if next() % 3 == 0 {
                -magnitude
            } else {
                magnitude
            };
        }
        let lambda = 1 + next() % u64::from(params.ac_quant).pow(2);
        let mut rows = RowCaches::default();
        let mut rates = CdfCoeffRates::new(&mut syntax, &block, &mut rows);
        let mut levels = vec![0; coeffs.len()];
        let (eob, coded) = tcq(
            crate::test_simd_backend(),
            &b,
            &coeffs,
            (&mut rates, &mut scratch),
            lambda,
            &mut levels,
        )
        .unwrap();
        check_trellis(&mut rates, &b, &coeffs, &levels, lambda, (eob, coded));
    }
}

/// The rate the trellis returns is that of its levels in the contexts of the writer, and the
/// reconstruction indices of those levels are the ones of the decoder, in blocks that use every
/// diagonal, `coeff_br` and remainders.
#[test]
fn rates_and_indices_of_dense_blocks_are_those_of_the_syntax() {
    let mut seed = 0x51f_u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut syntax = tcq_syntax(BitDepthIdc::Eight);
    let (mut rows, mut scratch) = (RowCaches::default(), TcqScratch::default());
    for case in 0..48 {
        let (tx_size, log2) = [(0, 2), (1, 3), (2, 4), (3, 5)][case % 4];
        let block = tx(0, tx_size, TxType::DctDct);
        let b = RdoqBlock {
            dc_q2: 300,
            ac_q2: 320,
            dq_denom: 2,
            bit_depth: BitDepth::Eight,
            log2_width: log2,
            log2_height: log2,
            plane: 0,
            tx_type: TxType::DctDct,
            qm: None,
        };
        let coeffs: Vec<_> = (0..1 << (2 * log2))
            .map(|_| (next() % (40 << (next() % 6))) as i32 * [1, -1][(next() % 2) as usize])
            .collect();
        let mut levels = vec![0; coeffs.len()];
        rows.invalidate();
        let mut rates = CdfCoeffRates::new(&mut syntax, &block, &mut rows);
        let buffers = (&mut rates, &mut scratch);
        let lambda = 1 + next() % 40_000;
        let backend = crate::test_simd_backend();
        let (eob, coded) = tcq(backend, &b, &coeffs, buffers, lambda, &mut levels).unwrap();
        let [found, distortion] =
            [lambda, 0].map(|lambda| path_cost(&mut rates, &b, &coeffs, &levels, lambda));
        let rate = Bits((found - distortion) / lambda);
        assert_eq!(coded.map(|(rate, _)| rate), Some(rate), "{case}");
        drop(rates);

        let mut indices = levels.clone();
        let mut state = 0;
        for &pos in type_scan(1 << log2, 1 << log2, TxType::DctDct).unwrap()[..eob]
            .iter()
            .rev()
        {
            let level = levels[usize::from(pos)];
            let index = tcq_index(state, level.unsigned_abs()).unwrap() as i32;
            indices[usize::from(pos)] = index * level.signum();
            state = tcq_next_state(state, level.unsigned_abs());
        }
        assert_eq!(syntax.decoder_quant(&block, &levels).unwrap(), indices);
    }
}

/// A level whose reconstruction index the decoder accepts passes; the next level does not.
#[test]
fn decoder_quant_refuses_indices_above_those_of_the_decoder() {
    let syntax = tcq_syntax(BitDepthIdc::Eight);
    let block = tx(0, 0, TxType::DctDct);
    let mut levels = [0; 16];
    for (level, passes) in [
        ((1 << 19) - 1, true),
        (1 - (1 << 19), true),
        (1 << 19, false),
        (1 << 20, false),
        (i32::MIN, false),
        (i32::MAX, false),
    ] {
        levels[0] = level;
        assert_eq!(
            syntax.decoder_quant(&block, &levels).is_ok(),
            passes,
            "{level}"
        );
    }
}

/// Of each quantizer one even and one odd level around the coefficient, each
/// with the exact change of the distortion. An even level can be zero.
#[test]
fn candidates_bracket_the_coefficient() {
    let b = RdoqBlock {
        dc_q2: 400,
        ac_q2: 320,
        dq_denom: 2,
        bit_depth: BitDepth::Eight,
        log2_width: 2,
        log2_height: 2,
        plane: 0,
        tx_type: TxType::DctDct,
        qm: None,
    };
    for coeff in -2000..2000 {
        let (quants, deltas) = candidates(&b, 1, coeff);
        for z in 0..2 {
            let levels = [2 * z, 2 * z + 1];
            assert_eq!(levels.map(|level| quants[level] & 1), [0, 1]);
            let state = (0..STATES).find(|&s| tcq_quantizer(s) == z).unwrap();
            let delta = |q: u32| {
                let dq = dequant_coefficient(
                    if coeff < 0 { -1 } else { 1 } * tcq_index(state, q).unwrap() as i32,
                    320,
                    2,
                    BitDepth::Eight,
                );
                i64::from(coeff - dq).pow(2) - i64::from(coeff).pow(2)
            };
            for level in levels {
                assert_eq!(deltas[level], delta(quants[level]), "{coeff} {z}");
            }
            assert_eq!(
                levels.map(|level| deltas[level]).into_iter().min(),
                (0..200u32).map(delta).min(),
                "{coeff} {z}"
            );
        }
    }
}

#[test]
fn trellis_prefix_matches_the_quantized_scan() {
    let backend = crate::test_simd_backend();
    let mut state = 0x5C17_0983u32;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        state
    };
    for log2_width in 2..=5 {
        for log2_height in 2..=5 {
            let tx_type = TxType::DctDct;
            let scan = super::type_scan(1 << log2_width, 1 << log2_height, tx_type).unwrap();
            let n = scan.len();
            let weights: Vec<_> = (0..n).map(|_| next() as u8).collect();
            let mut coeffs = vec![0; n];
            for qm in [None, Some(&weights[..]), Some(&weights[..n - 1])] {
                for (ac_q2, dq_denom) in [(321, 2), (1 << 24, 8), (3, 4), (1 << 25, 3)] {
                    let b = RdoqBlock {
                        dc_q2: 1024,
                        ac_q2,
                        dq_denom,
                        bit_depth: BitDepth::Ten,
                        log2_width,
                        log2_height,
                        plane: 0,
                        tx_type,
                        qm,
                    };
                    for count in [0, 1, 2, 3, 4, 5, n / 2, n - 1, n] {
                        coeffs.fill(0);
                        for (i, &pos) in scan[..count].iter().enumerate() {
                            let p = usize::from(pos);
                            let threshold = b.q2(p).div_ceil(8 * dq_denom) as i32;
                            coeffs[p] = match i % 5 {
                                0 => threshold,
                                1 => -threshold + 1,
                                2 => i32::MIN,
                                3 => i32::MAX,
                                _ => next() as i32,
                            };
                        }
                        let end = scan
                            .iter()
                            .rposition(|&p| {
                                let i = usize::from(p);
                                u64::from(coeffs[i].unsigned_abs()) * 8 * u64::from(dq_denom)
                                    >= u64::from(b.q2(i))
                            })
                            .map_or(0, |i| i + 1);
                        let dist = scan[..end]
                            .iter()
                            .map(|&p| {
                                let abs =
                                    coeffs[usize::from(p)].unsigned_abs().min(super::MAX_COEFF);
                                u64::from(abs).pow(2)
                            })
                            .sum();
                        assert_eq!(
                            super::trellis_prefix(backend, &b, &coeffs, scan),
                            (end, dist)
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn ac_step_matches_candidates_and_all_zero_early_exit() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let bound = 1i32 << (7 + u32::from(bit_depth.bits()));
        for dq_denom in [2u32, 4, 8] {
            for ac_q2 in [2u32, 17, 320, 4097, 1 << 24] {
                let b = RdoqBlock {
                    dc_q2: ac_q2,
                    ac_q2,
                    dq_denom,
                    bit_depth,
                    log2_width: 2,
                    log2_height: 2,
                    plane: 0,
                    tx_type: TxType::DctDct,
                    qm: None,
                };
                let step = super::AcStep::for_block(&b).unwrap();
                let t = ac_q2.div_ceil(8 * dq_denom) as i32;
                let mut edges = vec![
                    0,
                    1,
                    -1,
                    t - 1,
                    -t + 1,
                    t,
                    -t,
                    t + 1,
                    -t - 1,
                    bound - 1,
                    -bound,
                    bound,
                    i32::MAX,
                    i32::MIN,
                ];
                let mut s = 0x51a7_u32 ^ ac_q2 ^ dq_denom;
                for _ in 0..32 {
                    s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    edges.push(s as i32);
                }
                for coeff in edges {
                    assert_eq!(
                        crate::kernels::encode_simd!(simd => step.candidates(simd, coeff)),
                        candidates(&b, 1, coeff),
                        "{bit_depth:?} denom={dq_denom} q2={ac_q2} c={coeff}"
                    );
                }
            }
        }
    }
    let mut syntax = tcq_syntax(BitDepthIdc::Eight);
    let block = tx(0, 1, TxType::DctDct);
    let b = RdoqBlock {
        dc_q2: 320,
        ac_q2: 320,
        dq_denom: 2,
        bit_depth: BitDepth::Eight,
        log2_width: 3,
        log2_height: 3,
        plane: 0,
        tx_type: TxType::DctDct,
        qm: None,
    };
    let mut rows = RowCaches::default();
    let mut rates = CdfCoeffRates::new(&mut syntax, &block, &mut rows);
    let mut scratch = TcqScratch::default();
    let coeffs = [19i32; 64];
    let mut levels = [7i32; 64];
    let (eob, _) = tcq(
        crate::test_simd_backend(),
        &b,
        &coeffs,
        (&mut rates, &mut scratch),
        1024,
        &mut levels,
    )
    .unwrap();
    assert_eq!(eob, 0);
    assert!(levels.iter().all(|&l| l == 0));
}
