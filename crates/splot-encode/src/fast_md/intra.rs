// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra, palette, FSC, and IntraBC candidate ranking for `fast_md = 1..=3`.

use super::{FastMdInputs, rd_from_satd};
use crate::encoder_syntax::{
    ChromaMode, IntraMode, IntraModes, IntraTileSyntax, IntrabcModes, LeafBlock, MotionVector, Mrl,
    PALETTE_COLORS, TxPartition,
};
use crate::intra_frame::SourceResidualCoder;
use crate::mode_decision::{codable, leaf_rect};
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
    let (mut choice, mut cost, mut best_satd) =
        score_intra_modes(syntax, lambda, leaf, modes_slice, fast_intra)?;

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

    let copy = try_intrabc_leaf(syntax, coder, inputs, leaf, best_satd)?;
    if let Some((ibc, rd, sse)) = copy
        && (sse == 0 || screen_cands.is_none())
    {
        return Ok((ibc, rd));
    }
    if let Some(cands) = screen_cands {
        cands.push(choice);
        cands.extend(copy.map(|(ibc, ..)| ibc));
        if best_satd > 0 {
            push_screen_intra(syntax, coder, inputs, leaf, cands)?;
        }
        if leaf.has_chroma() {
            for cand in cands.iter_mut().filter(|cand| cand.intrabc.is_none()) {
                cand.modes.uv_mode = best_chroma_mode(syntax, coder, leaf, cand.modes, fast_intra)?;
            }
        }
        return Ok((cands[0], cost));
    }

    maybe_pick_screen_intra(syntax, coder, inputs, leaf, best_satd, &mut choice)?;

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
    cands: &mut Vec<LeafChoice>,
) -> crate::tile_writer::Result<()> {
    let fsc = inputs.preset.fsc && syntax.fsc_allowed(leaf);
    if fsc {
        let mut sad_mode = IntraMode::Dc;
        if let Some(block) = syntax.fast_intra_block(leaf)? {
            let samples = &mut syntax.samples;
            let costs = samples.fast_intra_costs(&block, &INTRA_MODES_L2, true)?;
            let modes = INTRA_MODES_L2.into_iter();
            let least = modes.min_by_key(|&mode| costs[mode as usize]);
            sad_mode = least.unwrap_or(sad_mode);
        }
        let satd_mode = cands[0].modes.y_mode;
        for y_mode in [sad_mode, satd_mode] {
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
    let distinct = if inputs.preset.palette && syntax.palette_allowed(leaf) {
        let palette = &mut coder.palette;
        palette.count_for_depth(&syntax.samples, leaf, coder.bit_depth)?
    } else {
        0
    };
    if !PaletteSearch::trial_sizes(distinct).is_empty() {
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
) -> crate::tile_writer::Result<Option<(LeafChoice, RdCost, u64)>> {
    let Some(search) = coder.intrabc else {
        return Ok(None);
    };
    let rect = leaf_rect(leaf)?;
    let (_, _, w, h) = rect;
    let area = (w * h) as u64;
    if inputs.level >= 2
        && if syntax.inter_frame() {
            w.min(h) > 32 || best_satd == 0
        } else {
            best_satd == 0
        }
    {
        return Ok(None);
    }
    let Some(checker) = syntax.intrabc_checker(leaf) else {
        return Ok(None);
    };
    let valid = |[row, col]: [i32; 2]| checker.valid(MotionVector { row, col });
    let small = inputs.preset.intrabc_small;
    let copy = syntax.samples.bv_search(search, rect, valid, small, None)?;
    let Some(([row, col], sse)) = copy else {
        return Ok(None);
    };
    if !(sse == 0
        || (sse <= area * 8 && sse.saturating_mul(32) < best_satd.saturating_mul(best_satd)))
    {
        return Ok(None);
    }
    let bv = MotionVector { row, col };
    let refs = syntax.intrabc_stack(leaf)?;
    let distance =
        |r: &MotionVector| (bv.row - r.row).unsigned_abs() + (bv.col - r.col).unsigned_abs();
    let drl = (0..refs.len())
        .min_by_key(|&i| distance(&refs[i]))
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
    Ok(Some((
        ibc,
        RdCost {
            distortion: sse,
            rate: Bits::whole(8),
        },
        sse,
    )))
}

#[inline(never)]
pub(super) fn maybe_pick_screen_intra(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    best_satd: u64,
    choice: &mut LeafChoice,
) -> crate::tile_writer::Result<Option<u64>> {
    let (w, h) = leaf.dimensions()?;
    let area = (w * h) as u64;
    let mut picked_satd = None;
    let allow_pal_here = inputs.level < 2
        || (!syntax.inter_frame() && w.max(h) <= 64)
        || (w.max(h) <= 32 && best_satd > (area >> 1));
    let distinct = if inputs.preset.palette && allow_pal_here && syntax.palette_allowed(leaf) {
        coder.palette.count(&syntax.samples, leaf)?
    } else {
        0
    };
    if distinct >= 2 {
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
            && choice.modes.angle_delta == 0
            && let Some(block) = syntax.fast_intra_block(leaf)?
            && let Some(pal) = coder.palette.palette(PALETTE_COLORS)
        {
            let mode = choice.modes.y_mode;
            let costs = syntax.samples.fast_intra_costs(&block, &[mode], true)?;
            let intra_sad = costs[mode as usize];
            let pal_sad = coder.palette.sad(&pal);
            if pal_sad.saturating_add((PALETTE_COLORS as u64) * 24) < intra_sad {
                choice.modes = IntraModes {
                    palette: Some(pal),
                    ..IntraModes::DC
                };
                picked_satd = Some(pal_sad.saturating_add((PALETTE_COLORS as u64) * 16));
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
                coder.luma_cost(syntax, &tx, (&d.levels, None), u128::MAX)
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
    lambda: Lambda,
    leaf: &LeafBlock,
    modes_list: &[IntraMode],
    sad_shortlist: bool,
) -> crate::tile_writer::Result<(LeafChoice, RdCost, u64)> {
    use IntraMode::{Dc, Horizontal, Paeth, Vertical};
    let (w, h) = leaf.dimensions()?;
    let size = (w.ilog2(), h.ilog2());
    let sad_per_bit = lambda.sse_per_bit_q16().isqrt();
    let rate_scale: u64 = if w.min(h) >= 8 { 8 } else { 4 };
    let fast = syntax.fast_intra_block(leaf)?;
    let shortlist = sad_shortlist && fast.is_some() && modes_list.len() > 2;
    let mut rank = |modes: &[IntraMode], sad: bool| -> crate::tile_writer::Result<_> {
        let scale = if sad { rate_scale >> 1 } else { rate_scale };
        let costs = match &fast {
            Some(block) => Some(syntax.samples.fast_intra_costs(block, modes, sad)?),
            None => None,
        };
        let mut top = [(u64::MAX, 0, 0, Dc); 2];
        for &y_mode in modes {
            let cost = if let Some(costs) = &costs {
                costs[y_mode as usize]
            } else {
                if modes_list.len() > 4 && !matches!(y_mode, Dc | Vertical | Horizontal | Paeth) {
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

/// Luma prediction SATD of `leaf` under `modes`, scaled to the 8x8 tile
/// basis of inter SATD when a lossless `>= 8x8` leaf is split into 4x4 units.
pub(super) fn intra_luma_satd(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    modes: IntraModes,
) -> crate::tile_writer::Result<u64> {
    let (w, h) = leaf.dimensions()?;
    let scale_4x4 = syntax.is_lossless() && w.min(h) >= 8;
    let blocks = syntax.plan_leaf(leaf, modes)?;
    let mut satd = 0u64;
    for (index, tx) in blocks.iter().enumerate() {
        if tx.plane == 0 {
            syntax.predict(index)?;
            let unit = syntax.samples.block_satd(tx)?;
            let shift = u32::from(scale_4x4 && tx.tx_size == 0);
            satd = satd.saturating_add(unit << shift);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_syntax::{EncoderReferences, Partition, PartitionNode, Samples};
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use crate::test_support::{
        Rng, assert_same_samples, decode, encode_units, moving_frames, raw_bytes,
    };
    use crate::{BitDepth, Config, PixelFormat, Preset, RateControlMode};
    use splot_core::headers::frame::TxMode;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

    fn test_syntax(qindex: u32, tx_mode: TxMode, luma: &[u16]) -> IntraTileSyntax {
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Monochrome,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags::default(),
        })
        .unwrap();
        let tx = KeyFrameTxParams {
            tx_mode,
            ..KeyFrameTxParams::default()
        };
        let core = build_key_frame_header(
            &seq,
            qindex,
            0,
            &FrameFilterParams::default(),
            tx,
            &FrameTiles::default(),
        )
        .unwrap();
        let refs = EncoderReferences::new(&seq).unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
        let source = Samples::with_luma(luma, 64, BitDepth::Eight).source();
        syntax.samples.set_source(&source).unwrap();
        let root = syntax.superblock_root(0, 0);
        syntax.begin_superblock(root);
        syntax
    }

    fn leaf_of_size(syntax: &IntraTileSyntax, target_w: usize, target_h: usize) -> LeafBlock {
        let mut node: PartitionNode = syntax.superblock_root(0, 0);
        loop {
            let (w, h) = node.dimensions().unwrap();
            if (w, h) == (target_w, target_h) {
                return syntax.leaf(node).unwrap();
            }
            let part = if w > target_w && (w >= h || h == target_h) {
                Partition::Vert
            } else {
                Partition::Horz
            };
            node = syntax.children(node, part).unwrap()[0];
        }
    }

    fn raw_luma_satd(syntax: &mut IntraTileSyntax, leaf: &LeafBlock) -> u64 {
        let blocks = syntax.plan_leaf(leaf, IntraModes::DC).unwrap();
        let mut sum = 0u64;
        for (index, tx) in blocks.iter().enumerate() {
            if tx.plane == 0 {
                syntax.predict(index).unwrap();
                sum += syntax.samples.block_satd(tx).unwrap();
            }
        }
        sum
    }

    #[test]
    fn lossless_intra_luma_satd_matches_inter_tile_scale() {
        let mut rng = Rng::new(42);
        let luma: Vec<u16> = (0..64 * 64).map(|_| (64 + rng.below(129)) as u16).collect();

        let sizes = [(16, 16), (8, 8), (8, 16), (16, 8), (4, 8), (8, 4), (4, 4)];

        let mut lossless = test_syntax(0, TxMode::Only4x4, &luma);
        for (w, h) in sizes {
            let leaf = leaf_of_size(&lossless, w, h);
            assert_eq!(leaf.dimensions().unwrap(), (w, h));
            let satd = intra_luma_satd(&mut lossless, &leaf, IntraModes::DC).unwrap();
            let raw = raw_luma_satd(&mut lossless, &leaf);
            let whole = lossless.samples.luma_satd((0, 0, w, h)).unwrap();
            if w.min(h) >= 8 {
                assert_eq!(satd, raw * 2, "lossless {w}x{h} must double 4x4 SATD sum");
                assert!(
                    satd * 5 >= whole * 4 && satd * 4 <= whole * 5,
                    "lossless {w}x{h}: scaled={satd} vs whole={whole}"
                );
            } else {
                assert_eq!(satd, raw, "lossless {w}x{h} must not double 4x4 SATD");
                assert_eq!(satd, whole, "lossless {w}x{h} must match 4x4 tile SATD");
            }
        }

        let mut lossy = test_syntax(96, TxMode::Select, &luma);
        for (w, h) in [(16, 16), (8, 8), (8, 16), (4, 8)] {
            let leaf = leaf_of_size(&lossy, w, h);
            assert_eq!(leaf.dimensions().unwrap(), (w, h));
            let satd = intra_luma_satd(&mut lossy, &leaf, IntraModes::DC).unwrap();
            let whole = lossy.samples.luma_satd((0, 0, w, h)).unwrap();
            assert_eq!(satd, whole, "lossy {w}x{h} SATD must stay unscaled");
        }
    }

    #[test]
    fn fast_md_lossless_round_trip_matches_source() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            for preset in [6, 8, 10] {
                let mut cfg = Config::new(72, 48);
                cfg.preset = Preset::new(preset).unwrap();
                cfg.bit_depth = bit_depth;
                cfg.chroma = PixelFormat::Yuv420;
                cfg.rate_control = RateControlMode::ConstantQp { qp: 0 };
                let frames = moving_frames(&cfg, 4);
                let mut source = Vec::new();
                for frame in &frames {
                    source.extend(raw_bytes(
                        frame.samples().iter().map(Vec::as_slice),
                        bit_depth,
                    ));
                }
                let stream = encode_units(&cfg, frames).concat();
                assert_same_samples(
                    &decode(&stream),
                    &source,
                    &format!("lossless p{preset} {bit_depth:?}"),
                );
            }
        }
    }
}
