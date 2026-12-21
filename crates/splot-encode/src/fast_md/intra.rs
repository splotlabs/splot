// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra, palette, FSC, and IntraBC candidate ranking for `fast_md = 1..=2`.

use super::{FastMdInputs, rd_from_satd};
use crate::encoder_syntax::{
    ChromaMode, IntraMode, IntraModes, IntraTileSyntax, IntrabcModes, LeafBlock, MotionVector, Mrl,
    PALETTE_COLORS, TxPartition,
};
use crate::intra_frame::SourceResidualCoder;
use crate::kernels::{BlockDims, kernels};
use crate::preset::FrameKind;
use crate::rd::{Bits, Lambda, RdCost};
use crate::tile_writer::{LeafChoice, ResidualCoder, TileWriterError};

/// Intra modes ranked at `fast_md = 1` before angle-delta probing.
pub(super) const INTRA_MODES_L1: [IntraMode; 13] = [
    IntraMode::Dc,
    IntraMode::Vertical,
    IntraMode::Horizontal,
    IntraMode::D45,
    IntraMode::D135,
    IntraMode::D113,
    IntraMode::D157,
    IntraMode::D203,
    IntraMode::D67,
    IntraMode::Smooth,
    IntraMode::SmoothVertical,
    IntraMode::SmoothHorizontal,
    IntraMode::Paeth,
];

/// Compact intra mode set ranked at `fast_md >= 2`.
const INTRA_MODES_L2: [IntraMode; 9] = [
    IntraMode::Dc,
    IntraMode::Vertical,
    IntraMode::Horizontal,
    IntraMode::Paeth,
    IntraMode::Smooth,
    IntraMode::SmoothVertical,
    IntraMode::SmoothHorizontal,
    IntraMode::D45,
    IntraMode::D135,
];

/// Compact intra modes tested on intra-gated inter leaves.
pub(super) const INTER_INTRA_MODES: [IntraMode; 5] = [
    IntraMode::Dc,
    IntraMode::Vertical,
    IntraMode::Horizontal,
    IntraMode::Smooth,
    IntraMode::Paeth,
];

/// Intra leaf winner for `fast_md = 1` (staged mode decision).
pub(super) fn intra_winner(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost)> {
    if let Some((y_mode, angle_delta)) = leaf.chroma_part_luma() {
        let base = IntraModes {
            y_mode,
            angle_delta,
            ..IntraModes::DC
        };
        let uv_mode = best_chroma_mode(syntax, coder, leaf, base, false, samples)?;
        let (w, h) = leaf.dimensions()?;
        return Ok((
            LeafChoice::largest(IntraModes { uv_mode, ..base }),
            RdCost {
                distortion: 0,
                rate: Bits::whole(2 + u32::from(w.min(h) > 4)),
            },
        ));
    }

    let (mut choice, mut cost, mut best_satd) =
        score_intra_modes(syntax, coder, lambda, leaf, &INTRA_MODES_L1, false, samples)?;

    if choice.modes.y_mode.is_directional() {
        let base_mode = choice.modes;
        let mut best_angle_satd = best_satd;
        for delta in [-2i8, -1, 1, 2] {
            let cand = IntraModes {
                angle_delta: delta,
                ..base_mode
            };
            if let Ok(satd) = intra_luma_satd(syntax, coder, leaf, cand, samples)
                && satd < best_angle_satd
            {
                best_angle_satd = satd;
                choice.modes = cand;
            }
        }
        best_satd = best_angle_satd;
    }

    let mrl_max = inputs.preset.mrl_trials.min(2);
    if mrl_max > 0 && choice.modes.y_mode.is_directional() {
        let base_mode = choice.modes;
        let not_4x4 = leaf.dimensions().is_ok_and(|d| d != (4, 4));
        for index in 1..=mrl_max {
            for secondary in [false, true] {
                if secondary && !not_4x4 {
                    continue;
                }
                let cand = IntraModes {
                    mrl: Mrl { index, secondary },
                    ..base_mode
                };
                if let Ok(satd) = intra_luma_satd(syntax, coder, leaf, cand, samples)
                    && satd < best_satd
                {
                    best_satd = satd;
                    choice.modes = cand;
                }
            }
        }
    }

    if let Some((ibc, rd, _)) = try_intrabc_leaf(syntax, coder, inputs, leaf, best_satd) {
        return Ok((ibc, rd));
    }

    maybe_pick_screen_intra(syntax, coder, inputs, leaf, samples, best_satd, &mut choice)?;

    if leaf.has_chroma() && choice.modes.palette.is_none() {
        choice.modes.uv_mode = best_chroma_mode(syntax, coder, leaf, choice.modes, false, samples)?;
    }
    cost.rate += Bits::whole(2);
    Ok((choice, cost))
}

/// Fast intra leaf selection (key frames or forced-intra leaves).
pub(super) fn choose_intra_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost)> {
    if let Some((y_mode, angle_delta)) = leaf.chroma_part_luma() {
        let base = IntraModes {
            y_mode,
            angle_delta,
            ..IntraModes::DC
        };
        let uv_mode = best_chroma_mode(syntax, coder, leaf, base, inputs.level >= 2, samples)?;
        let choice = LeafChoice::largest(IntraModes { uv_mode, ..base });
        let (w, h) = leaf.dimensions()?;
        return Ok((
            choice,
            RdCost {
                distortion: 0,
                rate: Bits::whole(2 + u32::from(w.min(h) > 4)),
            },
        ));
    }

    let is_key = inputs.context.frame == FrameKind::Key;
    let screen_tools = inputs.preset.palette || inputs.preset.fsc || coder.intrabc.is_some();
    let modes_slice: &[IntraMode] = if inputs.level >= 2 {
        &INTRA_MODES_L2
    } else {
        &INTRA_MODES_L1
    };
    let (mut choice, mut cost, best_satd) = score_intra_modes(
        syntax,
        coder,
        lambda,
        leaf,
        modes_slice,
        inputs.level >= 2,
        samples,
    )?;

    if (inputs.level == 1 || (inputs.level >= 2 && is_key && !screen_tools))
        && choice.modes.y_mode.is_directional()
    {
        let base_mode = choice.modes;
        let mut best_angle_satd = u64::MAX;
        for delta in [-1i8, 0, 1] {
            let cand = IntraModes {
                angle_delta: delta,
                ..base_mode
            };
            if let Ok(satd) = intra_luma_satd(syntax, coder, leaf, cand, samples)
                && satd < best_angle_satd
            {
                best_angle_satd = satd;
                choice.modes = cand;
            }
        }
    }

    if let Some((ibc, rd, _)) = try_intrabc_leaf(syntax, coder, inputs, leaf, best_satd) {
        return Ok((ibc, rd));
    }

    maybe_pick_screen_intra(syntax, coder, inputs, leaf, samples, best_satd, &mut choice)?;

    if leaf.has_chroma() && choice.modes.palette.is_none() {
        choice.modes.uv_mode = best_chroma_mode(
            syntax,
            coder,
            leaf,
            choice.modes,
            inputs.level >= 2,
            samples,
        )?;
    }
    cost.rate += Bits::whole(2);
    Ok((choice, cost))
}

pub(super) fn try_intrabc_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    best_satd: u64,
) -> Option<(LeafChoice, RdCost, u64)> {
    let search = coder.intrabc?;
    let (w, h) = leaf.dimensions().ok()?;
    let area = (w * h) as u64;
    if inputs.level >= 2
        && if syntax.inter_frame() {
            w.min(h) > 32 || best_satd == 0
        } else {
            best_satd == 0
        }
    {
        return None;
    }
    let checker = syntax.intrabc_checker(leaf)?;
    let (luma, stride, ..) = coder.source.luma();
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let ([row, col], sse) = search.search(
        (luma, stride),
        rect,
        |[row, col]| checker.valid(MotionVector { row, col }),
        inputs.preset.intrabc_small,
    )?;
    if !(sse == 0
        || (sse <= area * 8 && sse.saturating_mul(32) < best_satd.saturating_mul(best_satd)))
    {
        return None;
    }
    let bv = MotionVector { row, col };
    let drl = syntax
        .intrabc_ref_bvs(leaf)
        .ok()
        .and_then(|refs| {
            (0..refs.len()).min_by_key(|&i| {
                (bv.row - refs[i].row).unsigned_abs() + (bv.col - refs[i].col).unsigned_abs()
            })
        })
        .unwrap_or(0);
    let ibc = LeafChoice {
        modes: IntraModes::DC,
        tx_partition: TxPartition::None,
        inter: None,
        intrabc: Some(IntrabcModes {
            bv,
            drl,
            morph: false,
        }),
        dpcm: crate::encoder_syntax::Dpcm::OFF,
        lossless_tx_size: false,
    };
    Some((
        ibc,
        RdCost {
            distortion: sse,
            rate: Bits::whole(8),
        },
        sse,
    ))
}

pub(super) fn maybe_pick_screen_intra(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
    best_satd: u64,
    choice: &mut LeafChoice,
) -> crate::tile_writer::Result<Option<u64>> {
    let (w, h) = leaf.dimensions()?;
    let area = (w * h) as u64;
    let mut picked_satd = None;
    let allow_pal_here = inputs.level < 2
        || (!syntax.inter_frame() && w.max(h) <= 64)
        || (w.max(h) <= 32 && best_satd > (area >> 1));
    if inputs.preset.palette
        && allow_pal_here
        && syntax.palette_allowed(leaf)
        && let Ok(distinct) = coder.palette.count(coder.source, leaf)
        && distinct >= 2
    {
        if distinct <= PALETTE_COLORS
            && best_satd > (distinct as u64) * 8
            && let Some(pal) = coder.palette.palette(distinct)
        {
            choice.modes = IntraModes {
                palette: Some(pal),
                ..IntraModes::DC
            };
            picked_satd = Some((distinct as u64) * 4);
        } else if (inputs.level < 2 || (!syntax.inter_frame() && w.max(h) <= 32))
            && distinct <= 32
            && best_satd > area * 3
            && let Ok(dims) = BlockDims::new(w, h)
            && syntax.fast_luma_intra_edges(leaf)?.is_some_and(|edges| {
                edges
                    .predict_luma(choice.modes.y_mode, choice.modes.angle_delta, samples)
                    .unwrap_or(false)
            })
            && let Some(pal) = coder.palette.palette(PALETTE_COLORS)
        {
            let (luma, stride, ..) = coder.source.luma();
            let (x, y) = (leaf.col4() * 4, leaf.row4() * 4);
            let intra_sad =
                u64::from(kernels().sad(&luma[y * stride + x..], stride, samples, w, dims));
            let colors = pal.colors();
            if let Ok(map) = coder.palette.map(coder.source, leaf, &pal) {
                let mut pal_sad = 0u64;
                for r in 0..h {
                    let row = &luma[(y + r) * stride + x..][..w];
                    let mrow = &map[r * w..][..w];
                    for c in 0..w {
                        pal_sad += u64::from(row[c].abs_diff(colors[usize::from(mrow[c])]));
                    }
                }
                if pal_sad.saturating_add((PALETTE_COLORS as u64) * 24) < intra_sad {
                    choice.modes = IntraModes {
                        palette: Some(pal),
                        ..IntraModes::DC
                    };
                    picked_satd = Some(pal_sad.saturating_add((PALETTE_COLORS as u64) * 16));
                }
            }
        }
    }

    if choice.modes.palette.is_none()
        && (inputs.preset.fsc || inputs.preset.idtx_intra)
        && syntax.fsc_allowed(leaf)
        && best_satd
            > area
                * if inputs.level >= 2 && syntax.inter_frame() {
                    2
                } else if inputs.level >= 2 {
                    4
                } else {
                    2
                }
        && (inputs.level < 2 || w.max(h) <= 32)
    {
        let dct_modes = choice.modes;
        let fsc_modes = IntraModes {
            fsc: true,
            ..dct_modes
        };
        if inputs.level >= 2 {
            let fast_eval = |syntax: &mut IntraTileSyntax,
                             coder: &mut SourceResidualCoder<'_>,
                             modes: IntraModes,
                             samples: &mut Vec<u16>|
             -> Option<(bool, u64)> {
                let blocks = syntax.plan_leaf(leaf, modes).ok()?;
                let tx = blocks.first().copied().filter(|t| t.plane == 0)?;
                syntax.predict_into(0, samples).ok()?;
                let prev_cand = coder.candidate;
                coder.candidate = true;
                let coded = coder.code(syntax, &tx, samples);
                coder.candidate = prev_cand;
                let d = coded.ok()?;
                let mut nz = 0u64;
                let mut mag = 0u64;
                for &v in &d.levels {
                    if v != 0 {
                        nz += 1;
                        mag += u64::from(v.unsigned_abs());
                    }
                }
                Some((d.levels.is_empty(), nz * 6 + mag))
            };
            if let Some((dct_empty, c_dct)) = fast_eval(syntax, coder, dct_modes, samples)
                && !dct_empty
                && let Some((_, c_fsc)) = fast_eval(syntax, coder, fsc_modes, samples)
                && c_fsc.saturating_add(4) < c_dct
            {
                choice.modes = fsc_modes;
                picked_satd = Some((best_satd * 3) / 4);
            }
        } else {
            let eval_mode = |syntax: &mut IntraTileSyntax,
                             coder: &mut SourceResidualCoder<'_>,
                             modes: IntraModes,
                             samples: &mut Vec<u16>|
             -> Option<u128> {
                let blocks = syntax.plan_leaf(leaf, modes).ok()?;
                let tx = blocks.first().copied().filter(|t| t.plane == 0)?;
                syntax.predict_into(0, samples).ok()?;
                let d = coder.code(syntax, &tx, samples).ok()?;
                coder.luma_cost(syntax, &tx, samples, &d.levels).ok()?
            };
            if let (Some(c_dct), Some(c_fsc)) = (
                eval_mode(syntax, coder, dct_modes, samples),
                eval_mode(syntax, coder, fsc_modes, samples),
            ) && c_fsc < c_dct
            {
                choice.modes = fsc_modes;
                picked_satd = Some((best_satd * 3) / 4);
            }
        }
    }
    Ok(picked_satd)
}

pub(super) fn score_intra_modes(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    lambda: Lambda,
    leaf: &LeafBlock,
    modes_list: &[IntraMode],
    sad_shortlist: bool,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost, u64)> {
    let (w, h) = leaf.dimensions()?;
    let size = (w.ilog2(), h.ilog2());
    let sad_per_bit = lambda.sse_per_bit_q16().isqrt();
    let rate_scale: u64 = if w.min(h) >= 8 { 8 } else { 4 };
    let fast_edges = syntax.fast_luma_intra_edges(leaf)?;
    let (luma, stride, ..) = coder.source.luma();
    let (x, y) = (leaf.col4() * 4, leaf.row4() * 4);
    let dims = BlockDims::new(w, h).ok();

    let mut best: Option<(u64, u64, u32, IntraModes)> = None;
    if sad_shortlist
        && let (Some(edges), Some(dims)) = (fast_edges.as_ref(), dims)
        && modes_list.len() > 2
    {
        let mut ranked = [(u64::MAX, IntraMode::Dc, 2u32); 13];
        let mut rlen = 0usize;
        for &y_mode in modes_list {
            if edges.predict_luma(y_mode, 0, samples)? {
                let sad =
                    u64::from(kernels().sad(&luma[y * stride + x..], stride, samples, w, dims));
                let est_bits = match y_mode {
                    IntraMode::Dc => 2u32,
                    IntraMode::Vertical | IntraMode::Horizontal => 3,
                    _ => 5,
                };
                let bit_sad = (Bits::whole(est_bits).0 * sad_per_bit) >> 16;
                ranked[rlen] = (
                    sad.saturating_add((rate_scale >> 1) * bit_sad),
                    y_mode,
                    est_bits,
                );
                rlen += 1;
            }
        }
        let top_k = if modes_list.len() > 5 { 2 } else { 1 }.min(rlen);
        if top_k > 0 {
            ranked[..rlen].sort_unstable_by_key(|&(s, ..)| s);
            for &(_, y_mode, est_bits) in &ranked[..top_k] {
                if edges.predict_luma(y_mode, 0, samples)? {
                    let satd = kernels().satd(&luma[y * stride + x..], stride, samples, w, dims);
                    let bit_sad = (Bits::whole(est_bits).0 * sad_per_bit) >> 16;
                    let score = satd.saturating_add(rate_scale * bit_sad);
                    let modes = IntraModes {
                        y_mode,
                        ..IntraModes::DC
                    };
                    if best.is_none_or(|(b, ..)| score < b) {
                        best = Some((score, satd, est_bits, modes));
                    }
                }
            }
            if let Some((_, satd, bits, winner)) = best {
                return Ok((
                    LeafChoice::largest(winner),
                    rd_from_satd(lambda, satd, size, bits),
                    satd,
                ));
            }
        }
    }
    for &y_mode in modes_list {
        let satd = if let (Some(edges), Some(dims)) = (fast_edges.as_ref(), dims)
            && edges.predict_luma(y_mode, 0, samples)?
        {
            kernels().satd(&luma[y * stride + x..], stride, samples, w, dims)
        } else {
            if fast_edges.is_none()
                && modes_list.len() > 4
                && !matches!(
                    y_mode,
                    IntraMode::Dc | IntraMode::Vertical | IntraMode::Horizontal | IntraMode::Paeth
                )
            {
                continue;
            }
            let modes = IntraModes {
                y_mode,
                ..IntraModes::DC
            };
            let Ok(satd) = intra_luma_satd(syntax, coder, leaf, modes, samples) else {
                continue;
            };
            satd
        };
        let modes = IntraModes {
            y_mode,
            ..IntraModes::DC
        };
        let est_bits = match y_mode {
            IntraMode::Dc => 2u32,
            IntraMode::Vertical | IntraMode::Horizontal => 3,
            _ => 5,
        };
        let bit_sad = (Bits::whole(est_bits).0 * sad_per_bit) >> 16;
        let score = satd.saturating_add(rate_scale * bit_sad);
        if best.is_none_or(|(b, ..)| score < b) {
            best = Some((score, satd, est_bits, modes));
        }
    }
    let (_, satd, bits, winner) = best.ok_or(TileWriterError::Shape("no intra mode"))?;
    Ok((
        LeafChoice::largest(winner),
        rd_from_satd(lambda, satd, size, bits),
        satd,
    ))
}

pub(super) fn intra_luma_satd(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    modes: IntraModes,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<u64> {
    let blocks = syntax.plan_leaf(leaf, modes)?;
    let mut satd = 0u64;
    for (index, tx) in blocks.iter().enumerate() {
        if tx.plane == 0 {
            syntax.predict_into(index, samples)?;
            satd += coder.source.satd(tx, samples)?;
        }
    }
    Ok(satd)
}

pub(super) fn best_chroma_mode(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    base: IntraModes,
    fast_chroma: bool,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<ChromaMode> {
    let mut candidates = [ChromaMode::Intra(IntraMode::Dc); 4];
    let mut len = 1usize;
    let inter_fast = fast_chroma && syntax.inter_frame();
    let small_chroma = leaf.dimensions().is_ok_and(|(w, h)| w.max(h) < 32);
    if fast_chroma && !small_chroma && syntax.inter_frame() && !coder.fast_zero_cache.is_screen() {
        return Ok(ChromaMode::Intra(IntraMode::Dc));
    }
    let allow_cfl = syntax.cfl_allowed(leaf);
    if !inter_fast && base.y_mode != IntraMode::Dc {
        candidates[len] = ChromaMode::Intra(base.y_mode);
        len += 1;
    } else if !fast_chroma {
        candidates[len] = ChromaMode::Intra(IntraMode::Smooth);
        len += 1;
    }
    if allow_cfl {
        candidates[len] = ChromaMode::CflDerived;
        len += 1;
    } else if inter_fast && base.y_mode != IntraMode::Dc {
        candidates[len] = ChromaMode::Intra(base.y_mode);
        len += 1;
    }
    let uv_area = if leaf.has_chroma() {
        let (lw, lh) = leaf.dimensions()?;
        ((lw >> 1) * (lh >> 1)).max(1) as u64
    } else {
        1
    };
    let mut luma_ready = leaf.chroma_part_luma().is_some();
    let mut best = (u64::MAX, ChromaMode::Intra(IntraMode::Dc));
    for (cand_idx, &uv_mode) in candidates[..len].iter().enumerate() {
        let modes = IntraModes { uv_mode, ..base };
        let Ok(blocks) = syntax.plan_leaf(leaf, modes) else {
            continue;
        };
        if uv_mode == ChromaMode::CflDerived && !luma_ready {
            for (index, tx) in blocks.iter().enumerate() {
                if tx.plane == 0 {
                    syntax.predict_into(index, samples)?;
                }
            }
            luma_ready = true;
        }
        let mut satd = 0u64;
        for (index, tx) in blocks.iter().enumerate() {
            if tx.plane > 0 {
                syntax.predict_into(index, samples)?;
                satd += coder.source.satd(tx, samples)?;
            }
        }
        if satd < best.0 {
            best = (satd, uv_mode);
        }
        if fast_chroma && cand_idx == 0 && satd <= uv_area.saturating_mul(3) {
            return Ok(uv_mode);
        }
    }
    Ok(best.1)
}
