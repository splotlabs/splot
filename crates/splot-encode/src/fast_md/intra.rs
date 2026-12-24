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
use crate::mode_decision::codable;
use crate::palette::PaletteSearch;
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

/// The intra choice of `leaf` and its estimated cost. SATD does not price a
/// palette, a copy with a loss or a residual without a transform, so
/// `screen_cands` gets them and the choice for a trial.
#[inline(never)]
pub(super) fn choose_intra_leaf(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
    screen_cands: Option<&mut Vec<LeafChoice>>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost)> {
    let fast_intra = inputs.level >= 2;
    if let Some((y_mode, angle_delta)) = leaf.chroma_part_luma() {
        let base = IntraModes {
            y_mode,
            angle_delta,
            ..IntraModes::DC
        };
        let uv_mode = best_chroma_mode(syntax, coder, leaf, base, fast_intra)?;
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
    let modes_slice: &[IntraMode] = if fast_intra {
        &INTRA_MODES_L2
    } else {
        &INTRA_MODES_L1
    };
    let (mut choice, mut cost, mut best_satd) = score_intra_modes(
        syntax,
        coder,
        lambda,
        leaf,
        modes_slice,
        fast_intra,
        samples,
    )?;

    if (inputs.level == 1 || (fast_intra && is_key && !screen_tools))
        && choice.modes.y_mode.is_directional()
    {
        let base_mode = choice.modes;
        let deltas: &[i8] = if inputs.level == 1 {
            &[-2, -1, 1, 2]
        } else {
            &[-1, 1]
        };
        let mut best_angle_satd = best_satd;
        for &delta in deltas {
            let cand = IntraModes {
                angle_delta: delta,
                ..base_mode
            };
            if let Some(satd) = codable(intra_luma_satd(syntax, leaf, cand))?
                && satd < best_angle_satd
            {
                best_angle_satd = satd;
                choice.modes = cand;
            }
        }
        best_satd = best_angle_satd;
    }

    let mrl_max = inputs.preset.mrl_trials.min(2);
    if inputs.level == 1 && mrl_max > 0 && choice.modes.y_mode.is_directional() {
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
                if let Some(satd) = codable(intra_luma_satd(syntax, leaf, cand))?
                    && satd < best_satd
                {
                    best_satd = satd;
                    choice.modes = cand;
                }
            }
        }
    }

    let copy = try_intrabc_leaf(syntax, coder, inputs, leaf, best_satd);
    if let Some((ibc, rd, sse)) = copy
        && (sse == 0 || screen_cands.is_none())
    {
        return Ok((ibc, rd));
    }
    if let Some(cands) = screen_cands {
        cands.push(choice);
        cands.extend(copy.map(|(ibc, ..)| ibc));
        if best_satd > 0 {
            push_screen_intra(syntax, coder, inputs, leaf, samples, cands)?;
        }
        if leaf.has_chroma() {
            for cand in cands.iter_mut().filter(|cand| cand.intrabc.is_none()) {
                cand.modes.uv_mode = best_chroma_mode(syntax, coder, leaf, cand.modes, fast_intra)?;
            }
        }
        return Ok((cands[0], cost));
    }

    maybe_pick_screen_intra(syntax, coder, inputs, leaf, samples, best_satd, &mut choice)?;

    if leaf.has_chroma() && choice.modes.palette.is_none() {
        choice.modes.uv_mode = best_chroma_mode(syntax, coder, leaf, choice.modes, fast_intra)?;
    }
    cost.rate += Bits::whole(2);
    Ok((choice, cost))
}

/// Adds the candidates of `leaf` that code text without a transform to
/// `cands`: FSC with the mode of the best SAD and with the mode of `cands[0]`,
/// and palettes of 8, 4 and 2 colors.
fn push_screen_intra(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    samples: &mut Vec<u16>,
    cands: &mut Vec<LeafChoice>,
) -> crate::tile_writer::Result<()> {
    let fsc = inputs.preset.fsc && syntax.fsc_allowed(leaf);
    if fsc {
        let (w, h) = leaf.dimensions()?;
        let (luma, stride, ..) = coder.source.luma();
        let source = &luma[leaf.row4() * 4 * stride + leaf.col4() * 4..];
        let mut best = (u64::MAX, IntraMode::Dc);
        if let Some(edges) = syntax.fast_luma_intra_edges(leaf)?
            && let Ok(dims) = BlockDims::new(w, h)
        {
            for &mode in &INTRA_MODES_L2 {
                edges.predict_luma(mode, samples)?;
                let sad = u64::from(kernels().sad(source, stride, samples, w, dims));
                if sad < best.0 {
                    best = (sad, mode);
                }
            }
        }
        let satd_mode = cands[0].modes.y_mode;
        for y_mode in [best.1, satd_mode] {
            let cand = LeafChoice::largest(IntraModes {
                y_mode,
                fsc: true,
                ..IntraModes::DC
            });
            if !cands.contains(&cand) {
                cands.push(cand);
            }
        }
    }
    if inputs.preset.palette
        && syntax.palette_allowed(leaf)
        && let Ok(distinct) = coder
            .palette
            .count_for_depth(coder.source, leaf, coder.bit_depth)
        && !PaletteSearch::trial_sizes(distinct).is_empty()
    {
        for size in [PALETTE_COLORS, 4, 2] {
            let cand = coder.palette.palette(size).map(|palette| {
                LeafChoice::largest(IntraModes {
                    palette: Some(palette),
                    fsc,
                    ..IntraModes::DC
                })
            });
            cands.extend(cand.filter(|cand| !cands.contains(cand)));
        }
    }
    Ok(())
}

#[inline(never)]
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
        .intrabc_stack(leaf)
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

#[inline(never)]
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
                choice.modes.angle_delta == 0
                    && edges.predict_luma(choice.modes.y_mode, samples).is_ok()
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
                             modes: IntraModes|
             -> crate::tile_writer::Result<Option<(bool, u64)>> {
                let blocks = syntax.plan_leaf(leaf, modes)?;
                let Some(&tx) = blocks.first().filter(|t| t.plane == 0) else {
                    return Ok(None);
                };
                syntax.predict(0)?;
                let prev_cand = coder.candidate;
                coder.candidate = true;
                let coded = coder.code(syntax, &tx);
                coder.candidate = prev_cand;
                let d = coded?;
                let mut nz = 0u64;
                let mut mag = 0u64;
                for &v in &d.levels {
                    if v != 0 {
                        nz += 1;
                        mag += u64::from(v.unsigned_abs());
                    }
                }
                Ok(Some((d.levels.is_empty(), nz * 6 + mag)))
            };
            if let Some((dct_empty, c_dct)) =
                codable(fast_eval(syntax, coder, dct_modes))?.flatten()
                && !dct_empty
                && let Some((_, c_fsc)) = codable(fast_eval(syntax, coder, fsc_modes))?.flatten()
                && c_fsc.saturating_add(4) < c_dct
            {
                choice.modes = fsc_modes;
                picked_satd = Some((best_satd * 3) / 4);
            }
        } else {
            let eval_mode = |syntax: &mut IntraTileSyntax,
                             coder: &mut SourceResidualCoder<'_>,
                             modes: IntraModes|
             -> crate::tile_writer::Result<Option<u128>> {
                let blocks = syntax.plan_leaf(leaf, modes)?;
                let Some(&tx) = blocks.first().filter(|t| t.plane == 0) else {
                    return Ok(None);
                };
                syntax.predict(0)?;
                let d = coder.code(syntax, &tx)?;
                coder.luma_cost(syntax, &tx, &d.levels)
            };
            if let (Some(c_dct), Some(c_fsc)) = (
                codable(eval_mode(syntax, coder, dct_modes))?.flatten(),
                codable(eval_mode(syntax, coder, fsc_modes))?.flatten(),
            ) && c_fsc < c_dct
            {
                choice.modes = fsc_modes;
                picked_satd = Some((best_satd * 3) / 4);
            }
        }
    }
    Ok(picked_satd)
}

#[inline(never)]
pub(super) fn score_intra_modes(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    lambda: Lambda,
    leaf: &LeafBlock,
    modes_list: &[IntraMode],
    sad_shortlist: bool,
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<(LeafChoice, RdCost, u64)> {
    use IntraMode::{Dc, Horizontal, Paeth, Vertical};
    let (w, h) = leaf.dimensions()?;
    let size = (w.ilog2(), h.ilog2());
    let sad_per_bit = lambda.sse_per_bit_q16().isqrt();
    let rate_scale: u64 = if w.min(h) >= 8 { 8 } else { 4 };
    let fast_edges = syntax.fast_luma_intra_edges(leaf)?;
    let (luma, stride, ..) = coder.source.luma();
    let (x, y) = (leaf.col4() * 4, leaf.row4() * 4);
    let dims = BlockDims::new(w, h).ok();

    let fast = fast_edges.as_ref().zip(dims);
    let shortlist = sad_shortlist && fast.is_some() && modes_list.len() > 2;
    let direct = fast
        .map(|(edges, _)| edges.cardinal_costs(&luma[y * stride + x..], stride, shortlist))
        .transpose()?;
    let mut rank = |modes: &[IntraMode], sad: bool| -> crate::tile_writer::Result<_> {
        let scale = if sad { rate_scale >> 1 } else { rate_scale };
        let mut top = [(u64::MAX, 0, 0, Dc); 2];
        for &y_mode in modes {
            let cost = if sad == shortlist
                && let Some(&v) = direct.as_ref().and_then(|v| v.get(y_mode as usize))
            {
                u64::from(v)
            } else if let Some((edges, dims)) = fast {
                edges.predict_luma(y_mode, samples)?;
                let src = &luma[y * stride + x..];
                if sad {
                    u64::from(kernels().sad(src, stride, samples, w, dims))
                } else {
                    kernels().satd(src, stride, samples, w, dims)
                }
            } else {
                if fast_edges.is_none()
                    && modes_list.len() > 4
                    && !matches!(y_mode, Dc | Vertical | Horizontal | Paeth)
                {
                    continue;
                }
                let modes = IntraModes {
                    y_mode,
                    ..IntraModes::DC
                };
                let Some(cost) = codable(intra_luma_satd(syntax, leaf, modes))? else {
                    continue;
                };
                cost
            };
            let bits = match y_mode {
                Dc => 2,
                Vertical | Horizontal => 3,
                _ => 5,
            };
            let score = cost.saturating_add(scale * ((Bits::whole(bits).0 * sad_per_bit) >> 16));
            let item = (score, cost, bits, y_mode);
            if score < top[0].0 {
                top = [item, top[0]];
            } else if sad && score < top[1].0 {
                top[1] = item;
            }
        }
        Ok(top)
    };
    let selected;
    let candidates = if shortlist {
        selected = rank(modes_list, true)?.map(|(.., mode)| mode);
        &selected[..if modes_list.len() > 5 { 2 } else { 1 }]
    } else {
        modes_list
    };
    let (score, satd, bits, y_mode) = rank(candidates, false)?[0];
    if score == u64::MAX {
        return Err(TileWriterError::Shape("no intra mode"));
    }
    let winner = IntraModes {
        y_mode,
        ..IntraModes::DC
    };
    Ok((
        LeafChoice::largest(winner),
        rd_from_satd(lambda, satd, size, bits),
        satd,
    ))
}

pub(super) fn intra_luma_satd(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    modes: IntraModes,
) -> crate::tile_writer::Result<u64> {
    let blocks = syntax.plan_leaf(leaf, modes)?;
    let mut satd = 0u64;
    for (index, tx) in blocks.iter().enumerate() {
        if tx.plane == 0 {
            syntax.predict(index)?;
            satd += syntax.samples.block_satd(tx)?;
        }
    }
    Ok(satd)
}

#[inline(never)]
pub(super) fn best_chroma_mode(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    base: IntraModes,
    fast_chroma: bool,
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
                    syntax.predict(index)?;
                }
            }
            luma_ready = true;
        }
        let mut satd = 0u64;
        for (index, tx) in blocks.iter().enumerate() {
            if tx.plane > 0 {
                syntax.predict(index)?;
                satd += syntax.samples.block_satd(tx)?;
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
