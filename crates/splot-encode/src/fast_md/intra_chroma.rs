// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Chroma mode selection (`DC`, luma/smooth, derived/explicit CfL, zero-alpha,
//! and MHCCP) for `fast_md = 1..=3`.

use super::intra::{intra_scale, satd_rate};
use super::trace_estimated;
use crate::encoder_syntax::{ChromaMode, IntraMode, IntraModes, IntraTileSyntax, LeafBlock};
use crate::intra_frame::SourceResidualCoder;
use crate::tile_writer::LeafChoice;
use crate::trace::{ModeOutcome, SearchTrace};

/// The chroma mode of `leaf` with the least SATD and rate: DC, the luma mode, or
/// smooth next to a DC luma mode, derived CfL, and (when `!chroma_fast` and
/// enabled in the preset) O(1) explicit CfL with zero-alpha and MHCCP. Where the
/// luma of the leaf is not coded yet, cross-component predictions copy source
/// luma once and attenuate predicted chroma AC around DC by `qindex`.
#[inline(never)]
pub(super) fn best_chroma_mode(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    base: IntraModes,
) -> crate::tile_writer::Result<ChromaMode> {
    if coder.preset.intra_rate_rank && !coder.preset.chroma_fast.at(coder.context) {
        best_chroma_mode_attenuated(syntax, coder, leaf, base)
    } else {
        best_chroma_mode_impl::<false>(syntax, coder, leaf, base)
    }
}

/// Attenuated chroma mode selection when luma of the leaf is uncoded.
#[cold]
#[inline(never)]
fn best_chroma_mode_attenuated(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    base: IntraModes,
) -> crate::tile_writer::Result<ChromaMode> {
    best_chroma_mode_impl::<true>(syntax, coder, leaf, base)
}

#[expect(
    clippy::inline_always,
    reason = "measured: specializes hot non-attenuated p10 chroma path"
)]
#[inline(always)]
fn best_chroma_mode_impl<const ATTENUATE: bool>(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    base: IntraModes,
) -> crate::tile_writer::Result<ChromaMode> {
    let second = match base.y_mode {
        IntraMode::Dc => IntraMode::Smooth,
        luma => luma,
    };
    let ((w, h), (sx, sy)) = (leaf.dimensions()?, coder.subsampling);
    let units = if syntax.is_lossless() {
        (4, 4)
    } else {
        (w >> sx, h >> sy)
    };
    let scale = intra_scale(coder.chroma_lambda(), units);
    let traced = coder.trace.as_ref().map_or(0, SearchTrace::len);
    let luma_ready = leaf.chroma_part_luma().is_some();
    let mut copied_luma = false;
    let mut dc_uv: Option<[i32; 2]> = None;
    let mut best = (u64::MAX, ChromaMode::Intra(IntraMode::Dc));
    let cfl_ok = syntax.cfl_allowed(leaf);
    let mut candidates = [ChromaMode::Intra(IntraMode::Dc); 9];
    candidates[1] = ChromaMode::Intra(second);
    candidates[2] = ChromaMode::CflDerived;
    let mut total = if cfl_ok { 3 } else { 2 };
    if cfl_ok
        && (coder.preset.cfl_zero_alpha || coder.preset.cfl_rdo || coder.preset.mhccp)
        && !coder.preset.chroma_fast.at(coder.context)
    {
        total += collect_explicit_cfl_and_mhccp(
            syntax,
            coder,
            (leaf, base),
            (luma_ready, &mut copied_luma),
            &mut candidates[total..],
        )?;
    }
    for &uv_mode in &candidates[..total] {
        let modes = IntraModes { uv_mode, ..base };
        let cross = ATTENUATE && !matches!(uv_mode, ChromaMode::Intra(_));
        if cross && !luma_ready && dc_uv.is_none() && syntax.ibp_enabled() {
            dc_uv = syntax.flat_chroma_dc(leaf)?;
        }
        let Ok(blocks) = syntax.plan_leaf(leaf, modes) else {
            continue;
        };
        if !matches!(uv_mode, ChromaMode::Intra(_)) && !luma_ready && !copied_luma {
            copy_luma_blocks(syntax, &blocks, &mut copied_luma)?;
        }
        let mut satd = 0u64;
        let mut dc_pair = [0i32; 2];
        let need_dc = ATTENUATE
            && !luma_ready
            && !syntax.ibp_enabled()
            && uv_mode == ChromaMode::Intra(IntraMode::Dc);
        for (index, tx) in blocks.iter().enumerate() {
            if tx.plane > 0 {
                syntax.predict(index)?;
                if need_dc {
                    dc_pair[tx.plane - 1] = syntax.samples.first_sample(tx)?;
                }
                satd += if ATTENUATE
                    && cross
                    && !luma_ready
                    && let Some([du, dv]) = dc_uv
                {
                    syntax.samples.attenuated_cfl_satd(
                        tx,
                        if tx.plane == 1 { du } else { dv },
                        coder.qindex,
                    )?
                } else {
                    syntax.samples.block_satd(tx)?
                };
            }
        }
        if need_dc {
            dc_uv = Some(dc_pair);
        }
        let rate = satd_rate(syntax.chroma_mode_rate(leaf, modes)?, scale.1);
        if let Some(trace) = &mut coder.trace {
            let choice = LeafChoice::largest(modes);
            trace_estimated(trace, leaf, scale, 1..3, choice, (satd, rate));
        }
        if satd.saturating_add(rate) < best.0 {
            best = (satd.saturating_add(rate), uv_mode);
        }
    }
    if let Some(trace) = &mut coder.trace {
        let winner = LeafChoice::largest(IntraModes {
            uv_mode: best.1,
            ..base
        });
        trace.settle_unsettled(
            traced,
            &[winner.into()],
            (ModeOutcome::Selected, ModeOutcome::Rejected),
        );
    }
    Ok(best.1)
}

/// Copies source luma for uncoded luma transform units once before cross-plane
/// evaluation.
fn copy_luma_blocks(
    syntax: &mut IntraTileSyntax,
    blocks: &[crate::encoder_syntax::TransformBlock],
    copied_luma: &mut bool,
) -> crate::tile_writer::Result<()> {
    for tx in blocks {
        if tx.plane == 0 {
            syntax.samples.copy_source(tx)?;
        }
    }
    *copied_luma = true;
    Ok(())
}

/// Collects explicit CfL, zero-alpha, and MHCCP chroma modes into `out` and
/// returns the count appended.
#[cold]
#[inline(never)]
fn collect_explicit_cfl_and_mhccp(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    (leaf, base): (&LeafBlock, IntraModes),
    (luma_ready, copied_luma): (bool, &mut bool),
    out: &mut [ChromaMode],
) -> crate::tile_writer::Result<usize> {
    if !luma_ready
        && !*copied_luma
        && let Ok(blocks) = syntax.plan_leaf(
            leaf,
            IntraModes {
                uv_mode: ChromaMode::CflDerived,
                ..base
            },
        )
    {
        copy_luma_blocks(syntax, &blocks, copied_luma)?;
    }
    let mut len = 0usize;
    let mut push = |uv_mode: ChromaMode| {
        if let Some(slot) = out.get_mut(len) {
            *slot = uv_mode;
            len += 1;
        }
    };
    if let Some((su, sv)) = syntax.cfl_alpha_satds(leaf)? {
        let ((_, au), (_, av), _) = crate::kernels::cfl::best_alpha_pair(&su, &sv);
        if au != 0 && av != 0 {
            push(ChromaMode::Cfl {
                alpha_u: au,
                alpha_v: av,
            });
        }
        if coder.preset.cfl_zero_alpha {
            if av != 0 {
                push(ChromaMode::Cfl {
                    alpha_u: 0,
                    alpha_v: av,
                });
            }
            if au != 0 {
                push(ChromaMode::Cfl {
                    alpha_u: au,
                    alpha_v: 0,
                });
            }
        }
    }
    if coder.preset.mhccp && syntax.mhccp_allowed(leaf) {
        for direction in 0..3 {
            push(ChromaMode::Mhccp { direction });
        }
    }
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_syntax::{EncoderReferences, Partition, PartitionNode};
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use crate::padded_source::Source;
    use crate::preset::PRESETS;
    use crate::rd::Lambda;
    use crate::test_support::{Rng, assert_same_samples, decode, encode_units};
    use crate::{BitDepth, Config, PixelFormat, Preset, RateControlMode, SourceFrame};
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
    use splot_recon::PlaneId;

    fn setup_chroma_syntax(
        (format, chroma): (PixelFormat, ChromaFormatIdc),
        (bit_depth, bd_idc): (BitDepth, BitDepthIdc),
        qindex: u32,
        (mhccp, ibp): (bool, bool),
        planes: &[Vec<u16>; 3],
    ) -> (IntraTileSyntax, LeafBlock) {
        let mut cfg = Config::new(64, 64);
        (cfg.chroma, cfg.bit_depth) = (format, bit_depth);
        let sizes = cfg.plane_sizes().unwrap();
        let frame = SourceFrame::from_u16(
            &cfg,
            0,
            core::array::from_fn(|p| (planes[p].as_slice(), sizes[p].width())),
        )
        .unwrap();
        let source = Source::new(&frame, cfg.chroma, 64, 64);
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth: bd_idc,
            chroma,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                cfl: true,
                mhccp,
                ibp,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let core = build_key_frame_header(
            &seq,
            qindex,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default(),
        )
        .unwrap();
        let refs = EncoderReferences::new(&seq).unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
        syntax.samples.set_source(&source).unwrap();
        for (pid, buf) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().zip(planes) {
            syntax.samples.write_plane(pid, buf);
        }
        let q0 = syntax
            .children(syntax.superblock_root(0, 0), Partition::Horz)
            .unwrap()[1];
        let q1: PartitionNode = syntax.children(q0, Partition::Vert).unwrap()[1];
        let leaf = syntax.leaf(q1).unwrap();
        (syntax, leaf)
    }

    #[test]
    fn cfl_alpha_satds_matches_planned_cfl_prediction_on_interior_block() {
        for (format, chroma) in [
            (PixelFormat::Yuv420, ChromaFormatIdc::Yuv420),
            (PixelFormat::Yuv422, ChromaFormatIdc::Yuv422),
            (PixelFormat::Yuv444, ChromaFormatIdc::Yuv444),
        ] {
            for (bit_depth, bd_idc) in [
                (BitDepth::Eight, BitDepthIdc::Eight),
                (BitDepth::Ten, BitDepthIdc::Ten),
            ] {
                let mut cfg = Config::new(64, 64);
                (cfg.chroma, cfg.bit_depth) = (format, bit_depth);
                let sizes = cfg.plane_sizes().unwrap();
                let mut rng = Rng::new(0x9e37);
                let planes = core::array::from_fn(|p| {
                    let n = sizes[p].width() * sizes[p].height();
                    (0..n)
                        .map(|_| (rng.below(u64::from(bit_depth.max_sample()) + 1)) as u16)
                        .collect()
                });
                for ibp in [false, true] {
                    let (mut syntax, leaf) = setup_chroma_syntax(
                        (format, chroma),
                        (bit_depth, bd_idc),
                        100,
                        (false, ibp),
                        &planes,
                    );
                    let flat_dc = syntax.flat_chroma_dc(&leaf).unwrap().unwrap();
                    let zero_blocks = syntax
                        .plan_leaf(
                            &leaf,
                            IntraModes {
                                uv_mode: ChromaMode::Cfl {
                                    alpha_u: 0,
                                    alpha_v: 0,
                                },
                                ..IntraModes::DC
                            },
                        )
                        .unwrap();
                    for (idx, tx) in zero_blocks.iter().enumerate() {
                        if tx.plane == 1 || tx.plane == 2 {
                            syntax.predict(idx).unwrap();
                            assert_eq!(
                                syntax.samples.first_sample(tx).unwrap(),
                                flat_dc[tx.plane - 1],
                                "{format:?} {bit_depth:?} ibp={ibp}"
                            );
                        }
                    }
                    let (su, sv) = syntax.cfl_alpha_satds(&leaf).unwrap().unwrap();
                    let ((_, best_u), (_, best_v), _) =
                        crate::kernels::cfl::best_alpha_pair(&su, &sv);
                    let mut ref_u = (u64::MAX, 0i8);
                    let mut ref_v = (u64::MAX, 0i8);
                    for alpha in (-8..=8i8).filter(|&a| a != 0) {
                        let modes = IntraModes {
                            uv_mode: ChromaMode::Cfl {
                                alpha_u: alpha,
                                alpha_v: alpha,
                            },
                            ..IntraModes::DC
                        };
                        let blocks = syntax.plan_leaf(&leaf, modes).unwrap();
                        let (mut eu, mut ev) = (0u64, 0u64);
                        for (idx, tx) in blocks.iter().enumerate() {
                            if tx.plane > 0 {
                                syntax.predict(idx).unwrap();
                                let slot = if tx.plane == 1 { &mut eu } else { &mut ev };
                                *slot += syntax.samples.block_satd(tx).unwrap();
                            }
                        }
                        ref_u = ref_u.min((eu, alpha));
                        ref_v = ref_v.min((ev, alpha));
                    }
                    assert_eq!(
                        (best_u, best_v),
                        (ref_u.1, ref_v.1),
                        "{format:?} {bit_depth:?} ibp={ibp}"
                    );
                }
            }
        }
    }

    #[test]
    fn fast_md_explicit_cfl_zero_alpha_and_mhccp_pick_non_derived_on_mismatch() {
        let mut rng = Rng::new(71);
        let cells: Vec<u16> = (0..32 * 32).map(|_| (96 + rng.below(65)) as u16).collect();
        let y = (0..64 * 64)
            .map(|i| cells[i / 128 * 32 + i % 64 / 2])
            .collect();
        let u = vec![128; 32 * 32];
        let v = cells.iter().map(|&c| 240 - c).collect();
        let (mut syntax, leaf) = setup_chroma_syntax(
            (PixelFormat::Yuv420, ChromaFormatIdc::Yuv420),
            (BitDepth::Eight, BitDepthIdc::Eight),
            60,
            (true, false),
            &[y, u, v],
        );
        let mut preset = PRESETS[6];
        (preset.cfl_zero_alpha, preset.cfl_rdo, preset.mhccp) = (true, true, true);
        let lambda = Lambda::from_qindex(60, BitDepth::Eight).unwrap();
        let mut coder = SourceResidualCoder::new((1, 1), 60, BitDepth::Eight, &preset, lambda);
        let mode = best_chroma_mode(&mut syntax, &mut coder, &leaf, IntraModes::DC).unwrap();
        assert!(
            matches!(mode, ChromaMode::Cfl { alpha_u: 0, alpha_v } if alpha_v < 0)
                || matches!(mode, ChromaMode::Mhccp { .. }),
            "expected explicit zero-alpha CfL or MHCCP, got {mode:?}"
        );
    }

    #[test]
    fn best_chroma_mode_copies_source_luma_before_explicit_cfl_when_luma_uncoded() {
        let mut rng = Rng::new(93);
        let cells: Vec<u16> = (0..32 * 32).map(|_| (80 + rng.below(96)) as u16).collect();
        let y: Vec<u16> = (0..64 * 64)
            .map(|i| cells[i / 128 * 32 + i % 64 / 2])
            .collect();
        let u = vec![128; 32 * 32];
        let v = cells.iter().map(|&c| 240 - c).collect();
        let (mut syntax, leaf) = setup_chroma_syntax(
            (PixelFormat::Yuv420, ChromaFormatIdc::Yuv420),
            (BitDepth::Eight, BitDepthIdc::Eight),
            60,
            (false, false),
            &[y, u, v],
        );
        syntax.samples.write_plane(PlaneId::Y, &[0u16; 64 * 64]);
        let mut preset = PRESETS[2];
        (preset.cfl_zero_alpha, preset.cfl_rdo, preset.mhccp) = (true, true, false);
        let lambda = Lambda::from_qindex(60, BitDepth::Eight).unwrap();
        let mut coder = SourceResidualCoder::new((1, 1), 60, BitDepth::Eight, &preset, lambda);
        let mode = best_chroma_mode(&mut syntax, &mut coder, &leaf, IntraModes::DC).unwrap();
        assert!(
            matches!(mode, ChromaMode::Cfl { alpha_u: 0, alpha_v } if alpha_v < 0),
            "stale workspace Y must be replaced by source Y before cfl_alpha_satds, got {mode:?}"
        );
    }

    #[test]
    fn fast_md_lossless_dpcm_prescreens_and_round_trips() {
        let mut cfg = Config::new(64, 64);
        cfg.preset = Preset::new(3).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 0 };
        let y: Vec<u16> = (0..64 * 64).map(|i| ((i / 64) * 3 % 256) as u16).collect();
        let uv: Vec<u16> = (0..32 * 32).map(|i| ((i % 32) * 5 % 256) as u16).collect();
        let frame = SourceFrame::new(&cfg, 0, [y.clone(), uv.clone(), uv.clone()]).unwrap();
        let mut src = Vec::with_capacity(64 * 64 + 2 * 32 * 32);
        src.extend(y.iter().chain(&uv).chain(&uv).map(|&s| s as u8));
        let units = encode_units(&cfg, [frame]).concat();
        assert_same_samples(&decode(&units), &src, "fast_md lossless dpcm");
    }
}
