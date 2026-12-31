// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Mode syntax of encoder inter leaves: `comp_mode`, the single and compound
//! references, the modes, the DRL indices and `interp_filter` (§ 5.20.7.6,
//! § 5.20.7.10, § 5.20.7.11), produced by the decoder's own reads answering
//! for a target.

use super::blend::{CompoundType, CompoundTypeReads};
use super::*;
use splot_decode::codec_shared::prediction::inter::block::compound_path::{
    compound_all_opfl_reachable, compound_joint_mv_projection, compound_needs_interp_filter,
    compound_refinemv_active_after_blend, compound_refinemv_is_switchable,
    compound_refinemv_reachable, compound_switchable_opfl_reachable, compound_use_amvd_selector,
    compound_warp_blend, skip_mode_reference_pair, use_optflow_ctx, use_refinemv_ctx,
};
use splot_decode::codec_shared::prediction::inter::block::resolve::CompoundMotionSyntax;
use splot_decode::codec_shared::prediction::inter::block::syntax::{
    block_mv_precision_with, interp_filter_symbol, single_use_amvd_selector,
    use_per_block_mv_precision,
};
use splot_decode::codec_shared::prediction::inter::block::warp::{
    frame_mvd_sign_derivation_allowed, inter_mv_read_config, inter_mvd_sign_derivation_allowed,
    mvd_sign_derivation_block_scope_allowed,
};
use splot_decode::codec_shared::prediction::inter::compound::CompoundBlockSyntax;
use splot_decode::codec_shared::prediction::inter::compound::{
    CompoundParseInput, compound_reference_pair, compound_y_mode, non_joint_compound_mode,
    same_refs_compound_mode,
};
use splot_decode::codec_shared::prediction::inter::mode_symbols::InterModeSymbols;

/// `JOINT_NEWMV_SCALE_FACTOR_CNT` (§ 3): the `jmvd_scale_mode` values without
/// adaptive MVD.
pub const JMVD_SCALE_MODES: u8 = 5;
/// `JOINT_AMVD_SCALE_FACTOR_CNT` (§ 3): the `jmvd_scale_mode` values with
/// `use_amvd`.
pub const JMVD_AMVD_SCALE_MODES: u8 = 3;

/// The `pb_mv_precision` values a block codes.
const PB_MV_PRECISION_SYMBOLS: u8 =
    splot_decode::codec_shared::tile_payload::PB_MV_PRECISION_CDF_ROW_LEN as u8 - 1;

/// How the decoder reads the differences of one leaf (§ 5.20.7.13):
/// `MvPrecision`, `use_amvd`, and the derived-sign rule with its threshold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MvdCoding {
    pub(crate) precision: u8,
    pub(crate) use_amvd: bool,
    pub(crate) derive_sign: bool,
    pub(crate) derive_threshold: usize,
}

/// The compound choice of one leaf (§ 5.20.7.6), or a skip-mode leaf
/// (§ 5.20.7.10) whose `ref_frames` are the `skip_mode_frames` pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EncoderCompoundMotion {
    /// `(RefFrame[0], RefFrame[1])` as list indices.
    pub(crate) ref_frames: (i8, i8),
    /// `YMode`; a skip-mode block codes `NEAR_NEARMV`.
    pub(crate) y_mode: CompoundMode,
    /// `skip_mode`.
    pub(crate) skip_mode: bool,
    /// `RefMvIdx` of the paired stack.
    pub(crate) ref_mv_idx: usize,
    /// The two second-DRL indices of `NEAR_NEARMV` and `NEAR_NEWMV`.
    pub(crate) independent_idx: Option<[usize; 2]>,
    /// The signed differences, in the slots the decoder reads them into.
    pub(crate) mvd: [MotionVector; 2],
    /// `jmvd_scale_mode`.
    pub(crate) jmvd_scale_mode: u8,
    /// `use_amvd`, where the decoder reads it (`allow_amvd_mode`, § 5.20.7.6).
    pub(crate) use_amvd: bool,
    /// Block `MvPrecision` coded with `use_most_probable_precision = 0`;
    /// `None` takes `FrameMvPrecision`.
    pub(crate) precision: Option<u8>,
    /// `interp_filter`, where the decoder reads it.
    pub(crate) interp: ReconInterpolationFilter,
    /// `use_optflow`, where the decoder reads it (§ 5.20.7.6).
    pub(crate) use_optflow: bool,
    /// `use_local_warp`, where the decoder reads it (§ 5.20.7.14).
    pub(crate) local_warp: bool,
    /// `use_refinemv`, where the decoder reads it (§ 5.20.7.17); where it
    /// infers the flag, the block refines whenever refinement is reachable.
    pub(crate) use_refinemv: bool,
    /// The compound type and weight (§ 5.20.7.16, § 5.20.7.6); a skip-mode
    /// block codes the default.
    pub(crate) blend: CompoundType,
}

/// The decoder's refinement of a compound block (§ 5.20.7.6, § 5.20.7.17).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CompoundRefinement {
    /// Whether the block reads `use_optflow`.
    pub(crate) reads_optflow: bool,
    /// The `use_refinemv` selector, where the block reads the flag.
    pub(crate) refinemv_selector: Option<TileCdfSelector>,
    /// Whether the block predicts with optical flow, `REFINE_ALL` included.
    pub(crate) use_optflow: bool,
    /// Whether `use_refinemv` is read as `1` or inferred.
    pub(crate) refinemv_signalled: bool,
    /// `refinemv_switchable` of the decoder's motion syntax.
    pub(crate) refinemv_switchable: bool,
    /// The compound type syntax the block reads after `use_refinemv`.
    pub(crate) type_reads: CompoundTypeReads,
    /// The decoder's blend of the block.
    pub(crate) blend: mc::CompoundBlend,
}

impl CompoundRefinement {
    /// `use_refinemv` after the compound type: a masked block does not
    /// refine (§ 5.20.7.16 `DecidedAgainstRefinemv`).
    pub(crate) const fn use_refinemv(&self) -> bool {
        compound_refinemv_active_after_blend(self.refinemv_signalled, self.blend)
    }
}

impl EncoderMotion {
    /// Whether no two of the mode symbols and differences read one CDF row, as
    /// a second difference, a second DRL list and a DRL index above 2 do.
    pub(crate) const fn reads_rows_once(self) -> bool {
        let idx = match self {
            Self::Single(single) => single.ref_mv_idx,
            Self::Warp(warp) => warp.ref_mv_idx,
            Self::Compound(compound) => {
                if compound.independent_idx.is_some()
                    || matches!(compound.y_mode, CompoundMode::NewNew)
                {
                    return false;
                }
                compound.ref_mv_idx
            }
            Self::Bru { .. } => 0,
        };
        idx <= 2
    }

    /// The motion vector differences in coding order (§ 5.20.7.7).
    pub(crate) fn coded_mvds(self) -> splot_core::tile::InlineVec<MotionVector, 2> {
        use splot_core::tile::InlineVec;
        let zero = MotionVector::ZERO;
        match self {
            Self::Single(single) if single.mode == SINGLE_MODE_NEWMV => {
                InlineVec::from_array(zero, [single.mvd])
            }
            Self::Warp(warp) => match warp.mvd {
                Some(mvd) => InlineVec::from_array(zero, [mvd]),
                None => InlineVec::empty(zero),
            },
            Self::Compound(compound) if !compound.skip_mode => match compound.y_mode {
                CompoundMode::NearNew => InlineVec::from_array(zero, [compound.mvd[1]]),
                CompoundMode::NewNear | CompoundMode::JointNew => {
                    InlineVec::from_array(zero, [compound.mvd[0]])
                }
                CompoundMode::NewNew => InlineVec::from_array(zero, compound.mvd),
                CompoundMode::NearNear | CompoundMode::GlobalGlobal => InlineVec::empty(zero),
            },
            _ => InlineVec::empty(zero),
        }
    }
}

impl EncoderInterTile {
    /// The block precision record of `motion`.
    pub(crate) fn block_precision(&self, motion: EncoderMotion) -> BlockPrecisionRecord {
        match motion {
            EncoderMotion::Single(EncoderSingleMotion {
                precision: Some(precision),
                ..
            })
            | EncoderMotion::Compound(EncoderCompoundMotion {
                precision: Some(precision),
                ..
            })
            | EncoderMotion::Warp(EncoderWarpMotion {
                precision: Some(precision),
                ..
            }) => BlockPrecisionRecord::explicit(precision),
            EncoderMotion::Bru { .. } => BlockPrecisionRecord::explicit(
                splot_decode::codec_shared::prediction::inter::read_mv::MV_PRECISION_ONE_PEL,
            ),
            _ => BlockPrecisionRecord::most_probable(self.precision),
        }
    }

    /// How the decoder reads the differences of `motion`.
    pub(crate) fn mvd_coding(&self, motion: EncoderMotion) -> Result<MvdCoding> {
        let precision = self.block_precision(motion).mv_precision;
        let frame_allowed = frame_mvd_sign_derivation_allowed(
            &self.sequence,
            &self.core,
            inter_mv_read_config(&self.core)?,
        );
        let allowed = |use_amvd| {
            inter_mvd_sign_derivation_allowed(
                frame_allowed,
                SINGLE_MODE_NEWMV,
                use_amvd,
                MvReadConfig::inter(precision),
            )
        };
        let (use_amvd, derive_sign, derive_threshold) = match motion {
            EncoderMotion::Single(single) => (
                single.use_amvd,
                single.mode == SINGLE_MODE_NEWMV
                    && mvd_sign_derivation_block_scope_allowed(
                        if single.interintra.is_some() {
                            MotionMode::InterIntra
                        } else {
                            MotionMode::Simple
                        },
                        false,
                        None,
                    )
                    && allowed(single.use_amvd),
                1,
            ),
            EncoderMotion::Warp(_) | EncoderMotion::Bru { .. } => (false, false, 1),
            EncoderMotion::Compound(compound) => (
                compound.use_amvd,
                matches!(
                    compound.y_mode,
                    CompoundMode::JointNew | CompoundMode::NewNew
                ) && mvd_sign_derivation_block_scope_allowed(
                    if compound.local_warp {
                        MotionMode::LocalWarp
                    } else {
                        MotionMode::Simple
                    },
                    false,
                    Some(compound.ref_mv_idx),
                ) && allowed(compound.use_amvd),
                compound.y_mode.mvd_sign_derivation_threshold(),
            ),
        };
        Ok(MvdCoding {
            precision,
            use_amvd,
            derive_sign,
            derive_threshold,
        })
    }

    /// Whether the sequence enables adaptive MVD.
    pub(crate) fn enable_adaptive_mvd(&self) -> bool {
        self.sequence.inter.enable_adaptive_mvd
    }

    /// Whether the frame allows per-block MV precision (`FLEX_MVRES`).
    pub(crate) fn per_block_mv_precision(&self) -> bool {
        use_per_block_mv_precision(&self.sequence, &self.core)
    }

    /// The § 7.12.2.4 `base_list` (`0` or `1`) of `JOINT_NEWMV` for `refs`.
    pub(crate) fn joint_base_list(&self, refs: (i8, i8)) -> Result<u8> {
        Ok(self.joint_projection(refs)?.base_list)
    }

    /// Tile-level context for [`crate::encoder_syntax::MvRateLut`].
    pub(crate) fn mv_rate_context(&self) -> crate::encoder_syntax::MvRateContext {
        crate::encoder_syntax::MvRateContext {
            frame_precision: self.precision,
            per_block_precision: self.per_block_mv_precision(),
            use_amvd_frame: self.enable_adaptive_mvd(),
            mvd_sign_derive: self.sequence.inter.enable_mvd_sign_derive,
            allow_scc: self
                .core
                .allow_screen_content_tools
                .or_else(|| {
                    self.core
                        .inter
                        .as_ref()
                        .and_then(|i| i.allow_screen_content_tools)
                })
                .unwrap_or(false),
            is_compound: false,
            motion_simple: true,
            ref_mv_idx: 0,
        }
    }

    /// The explicit block precisions a `NEWMV` at `frontier` can code,
    /// finest first.
    pub(crate) fn newmv_precisions(&self, frontier: &DecodeBlockFrontier) -> Vec<u8> {
        let neighbour =
            block_neighbour_ctx(&self.grid, &self.block(frontier, (SINGLE_REF_FRAME0, None)));
        let mut out = Vec::new();
        for pb in 0..PB_MV_PRECISION_SYMBOLS {
            let read = block_mv_precision_with(
                use_per_block_mv_precision(&self.sequence, &self.core),
                &neighbour,
                self.precision,
                (true, false),
                &mut SelectorAnswers(|selector| match selector {
                    TileCdfSelector::UseMostProbablePrecision { .. } => 0,
                    _ => pb,
                }),
            );
            if let Ok(read) = read
                && !read.use_most_probable_precision
            {
                out.push(read.mv_precision);
            }
        }
        crate::sort_small_by(&mut out, |a, b| b < a);
        out.dedup();
        out
    }

    /// The `use_most_probable_precision` and `pb_mv_precision` symbols that
    /// code `target` for a block that codes `NEWMV` as `has_newmv`, answered
    /// through the decoder's own reads.
    pub(super) fn precision_symbols(
        &self,
        out: &mut Vec<(TileCdfSelector, u8)>,
        neighbour: &BlockNeighbourContext,
        has_newmv: bool,
        (target, use_amvd): (BlockPrecisionRecord, bool),
    ) -> Result<()> {
        let start = out.len();
        for pb in 0..PB_MV_PRECISION_SYMBOLS {
            out.truncate(start);
            let read = block_mv_precision_with(
                use_per_block_mv_precision(&self.sequence, &self.core),
                neighbour,
                self.precision,
                (has_newmv, use_amvd),
                &mut SelectorAnswers(|selector| {
                    let value = match selector {
                        TileCdfSelector::UseMostProbablePrecision { .. } => {
                            u8::from(target.use_most_probable_precision)
                        }
                        _ => pb,
                    };
                    out.push((selector, value));
                    value
                }),
            );
            if read.is_ok_and(|read| read == target) {
                return Ok(());
            }
        }
        Err(DecodeHeaderStateError::InvalidInterBlockModeState.into())
    }

    /// Whether a compound block of the frame can refine: the frame codes an
    /// `opfl_refine_type` other than `REFINE_NONE` or the sequence enables
    /// `use_refinemv`.
    pub(crate) fn refines_compound(&self) -> bool {
        self.core
            .inter
            .as_ref()
            .is_some_and(|inter| inter.opfl_refine_type.is_some_and(|refine| refine != 0))
            || self.sequence.inter.enable_refinemv
    }

    /// The refinement the decoder derives for `compound` at `frontier`.
    ///
    /// # Errors
    /// Returns the decoder's diagnostic where `compound` sets a flag the
    /// block does not read.
    pub(crate) fn compound_refinement(
        &self,
        frontier: &DecodeBlockFrontier,
        compound: EncoderCompoundMotion,
    ) -> Result<CompoundRefinement> {
        let choice = EncoderCompoundMotion {
            ref_mv_idx: 0,
            independent_idx: None,
            mvd: [MotionVector::ZERO; 2],
            ..compound
        };
        let key = (frontier.r, frontier.c, block_size4(frontier), choice);
        if let Some((last, refinement)) = self.last_refinement.get()
            && last == key
        {
            return Ok(refinement);
        }
        let refinement = self.derive_refinement(frontier, choice)?;
        self.last_refinement.set(Some((key, refinement)));
        Ok(refinement)
    }

    fn derive_refinement(
        &self,
        frontier: &DecodeBlockFrontier,
        compound: EncoderCompoundMotion,
    ) -> Result<CompoundRefinement> {
        let invalid =
            || -> DecodeError { DecodeHeaderStateError::InvalidInterBlockModeState.into() };
        if compound.skip_mode || !self.refines_compound() {
            if compound.use_optflow || compound.use_refinemv {
                return Err(invalid());
            }
            if compound.skip_mode && compound.blend != CompoundType::default() {
                return Err(invalid());
            }
            let type_reads = if compound.skip_mode {
                CompoundTypeReads::default()
            } else {
                self.compound_type_reads(frontier, compound, (false, false))?
            };
            return Ok(CompoundRefinement {
                type_reads,
                blend: self.compound_type_blend(compound, type_reads)?,
                ..CompoundRefinement::default()
            });
        }
        let (n4w, n4h) = block_size4(frontier);
        let opfl = self
            .core
            .inter
            .as_ref()
            .and_then(|inter| inter.opfl_refine_type)
            .ok_or(DecodeHeaderStateError::IncompleteInterFrameTools)?;
        let enable_refinemv = self.sequence.inter.enable_refinemv;
        let mut block = CompoundBlockSyntax {
            y_mode: compound.y_mode,
            use_optflow: false,
            ref_frame0: compound.ref_frames.0,
            ref_frame1: compound.ref_frames.1,
            mv0: MotionVector::ZERO,
            mv1: MotionVector::ZERO,
        };
        let facts = &self.ref_facts;
        let reads_optflow = compound_switchable_opfl_reachable(opfl, facts, block, n4w, n4h)?;
        if compound.use_optflow && !reads_optflow {
            return Err(invalid());
        }
        block.use_optflow = compound.use_optflow;
        let refinemv_switchable = compound_refinemv_is_switchable(block, opfl);
        let reached = !compound.local_warp
            && compound_refinemv_reachable(enable_refinemv, opfl, facts, block, n4w, n4h)?;
        let reads_refinemv = reached && refinemv_switchable;
        if compound.use_refinemv && !reads_refinemv {
            return Err(invalid());
        }
        let refinemv_signalled = reached && (!refinemv_switchable || compound.use_refinemv);
        let type_reads = self.compound_type_reads(
            frontier,
            compound,
            (refinemv_signalled, refinemv_switchable),
        )?;
        let blend = self.compound_type_blend(compound, type_reads)?;
        let all = compound_all_opfl_reachable(opfl, &self.ref_facts, block, n4w, n4h, blend)?;
        Ok(CompoundRefinement {
            reads_optflow,
            refinemv_selector: reads_refinemv.then(|| TileCdfSelector::UseRefinemv {
                ctx: use_refinemv_ctx(compound.y_mode, compound.use_optflow),
            }),
            use_optflow: compound.use_optflow || all,
            refinemv_signalled,
            refinemv_switchable,
            type_reads,
            blend,
        })
    }

    /// The filter the decoder predicts `motion` at `frontier` with, and the
    /// `interp_filter` symbol it reads for it (§ 5.20.7.6), if any.
    pub(crate) fn interp_filter(
        &self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
        refinement: &CompoundRefinement,
    ) -> Result<(ReconInterpolationFilter, Option<(TileCdfSelector, u8)>)> {
        if motion.skip_mode()
            || matches!(
                motion,
                EncoderMotion::Bru { .. }
                    | EncoderMotion::Single(EncoderSingleMotion { tip: true, .. })
            )
        {
            return Ok((ReconInterpolationFilter::EightTapSharp, None));
        }
        if let EncoderMotion::Compound(compound) = motion {
            if refinement.use_optflow || refinement.refinemv_signalled {
                return Ok((ReconInterpolationFilter::EightTapSharp, None));
            }
            if compound.local_warp {
                return Ok((ReconInterpolationFilter::EightTap, None));
            }
        }
        let (global, interp) = match motion {
            EncoderMotion::Single(single) => (single.mode == SINGLE_MODE_GLOBALMV, single.interp),
            EncoderMotion::Compound(compound) => (
                compound.y_mode == CompoundMode::GlobalGlobal,
                compound.interp,
            ),
            EncoderMotion::Warp(_) | EncoderMotion::Bru { .. } => {
                return Ok((ReconInterpolationFilter::EightTap, None));
            }
        };
        let (ref_frame0, ref_frame1) = motion.refs();
        match self.interp_filter_selector(frontier, (ref_frame0, ref_frame1.is_some()), global) {
            None => Ok((ReconInterpolationFilter::EightTap, None)),
            Some(_) if interp == ReconInterpolationFilter::Bilinear => {
                Err(DecodeHeaderStateError::InvalidInterpolationFilter.into())
            }
            Some(selector) => Ok((interp, Some((selector, interp_filter_symbol(interp))))),
        }
    }

    /// The `interp_filter` selector of a block at `frontier` over list
    /// reference `ref_frame0`, compound or not, that codes `GLOBALMV` or
    /// `GLOBAL_GLOBALMV` or not; `None` where the decoder reads no filter.
    pub(crate) fn interp_filter_selector(
        &self,
        frontier: &DecodeBlockFrontier,
        (ref_frame0, compound): (i8, bool),
        global: bool,
    ) -> Option<TileCdfSelector> {
        let (n4w, n4h) = block_size4(frontier);
        let needs = if compound {
            let y_mode = if global {
                CompoundMode::GlobalGlobal
            } else {
                CompoundMode::NearNear
            };
            compound_needs_interp_filter(n4w, n4h, y_mode, false)
        } else {
            let mode = if global {
                SINGLE_MODE_GLOBALMV
            } else {
                SINGLE_MODE_NEARMV
            };
            single_inter_needs_interp_filter(n4w, n4h, mode)
        };
        if !self.interp_switchable || !needs {
            return None;
        }
        let neighbour =
            block_neighbour_ctx(&self.grid, &self.block(frontier, (SINGLE_REF_FRAME0, None)));
        Some(TileCdfSelector::InterpFilter {
            ctx: neighbour.interp_filter_ctx(ref_frame0, compound),
        })
    }

    /// Whether the decoder reads `comp_mode` (§ 5.20.7.6) and `skip_mode`
    /// (§ 5.20.5.9) of a block at `frontier`.
    pub(crate) fn reads_compound_syntax(&self, frontier: &DecodeBlockFrontier) -> (bool, bool) {
        let (n4w, n4h) = block_size4(frontier);
        let allowed = is_comp_ref_allowed(n4w, n4h);
        let (reference_select, skip_mode_present) = self.compound_tools;
        let part = frontier.is_luma_part() || frontier.is_chroma_part();
        (
            reference_select && allowed,
            skip_mode_present && allowed && !part,
        )
    }

    /// The reference pairs `read_compound_ref` can code.
    pub(crate) fn compound_pairs(&self) -> &[(i8, i8)] {
        &self.compound_pairs
    }

    /// [`Self::compound_pairs`] from the § 5.20.7.11 walk of every pair.
    pub(super) fn derive_compound_pairs(&self) -> Vec<(i8, i8)> {
        let refs = self.num_total_refs() as i8;
        let input = self.compound_input(0, [true; 7]);
        (0..refs)
            .flat_map(|first| (first..refs).map(move |second| (first, second)))
            .filter(|&pair| codes_pair(input, pair))
            .collect()
    }

    /// Whether `pair` is one of [`Self::compound_pairs`].
    pub(crate) fn codes_pair(&self, pair: (i8, i8)) -> bool {
        self.compound_pairs.contains(&pair)
    }

    /// The `skip_mode_frames` pair of a skip-mode block at `frontier`.
    pub(crate) fn skip_mode_pair(&self, frontier: &DecodeBlockFrontier) -> Result<(i8, i8)> {
        let block = self.block(frontier, (SINGLE_REF_FRAME0, None));
        skip_mode_reference_pair(
            &self.ref_facts,
            self.num_total_refs(),
            &block_neighbour_ctx(&self.grid, &block),
            self.tip_ref_pair(),
            ByteOffset::new(0),
        )
    }

    /// Whether list `0` and list `1` of `compound` code a difference.
    pub(crate) fn coded_lists(&self, compound: &EncoderCompoundMotion) -> Result<[bool; 2]> {
        Ok(match compound.y_mode {
            _ if compound.skip_mode => [false; 2],
            CompoundMode::NearNew => [false, true],
            CompoundMode::NewNear => [true, false],
            CompoundMode::NewNew => [true; 2],
            CompoundMode::JointNew => {
                let base_list = self.joint_projection(compound.ref_frames)?.base_list;
                [base_list == 0, base_list == 1]
            }
            CompoundMode::NearNear | CompoundMode::GlobalGlobal => [false; 2],
        })
    }

    /// The differences that move the coded lists of `compound` at `frontier`
    /// to `targets`; the other lists keep their candidates.
    pub(crate) fn compound_mvd(
        &mut self,
        frontier: &DecodeBlockFrontier,
        compound: EncoderCompoundMotion,
        targets: [MotionVector; 2],
    ) -> Result<[MotionVector; 2]> {
        let lists = self.coded_lists(&compound)?;
        let base = self.motion_vectors(
            frontier,
            EncoderMotion::Compound(EncoderCompoundMotion {
                mvd: [MotionVector::ZERO; 2],
                ..compound
            }),
        )?;
        let mut mvd = [MotionVector::ZERO; 2];
        for list in (0..2).filter(|&list| lists[list]) {
            let slot = if compound.y_mode == CompoundMode::JointNew {
                0
            } else {
                list
            };
            mvd[slot] = MotionVector {
                row: targets[list].row - base[list].row,
                col: targets[list].col - base[list].col,
            };
        }
        Ok(mvd)
    }

    /// The mode symbols of `motion` at `frontier` in coding order, from
    /// `comp_mode` to the DRL indices, with the values the decoder reads.
    /// [`Self::keep_symbols`] takes them back.
    pub(crate) fn mode_symbols(
        &self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
    ) -> Result<ModeSymbols> {
        let of = match motion {
            EncoderMotion::Compound(compound) => {
                let choice = EncoderCompoundMotion {
                    mvd: [MotionVector::ZERO; 2],
                    ..compound
                };
                Some((frontier.r, frontier.c, block_size4(frontier), choice))
            }
            _ => None,
        };
        let mut symbols = self.symbols.take();
        let kept = of.is_some() && symbols.of == of;
        if !kept || cfg!(debug_assertions) {
            let last = kept.then(|| symbols.list.clone());
            self.derive_mode_symbols(frontier, motion, &mut symbols.list)?;
            debug_assert!(last.is_none_or(|last| last == symbols.list), "{motion:?}");
            symbols.of = of;
        }
        Ok(symbols)
    }

    /// An empty list for the symbols of a motion.
    pub(crate) fn no_symbols(&self) -> ModeSymbols {
        let mut symbols = self.symbols.take();
        symbols.of = None;
        symbols.list.clear();
        symbols
    }

    /// Keeps `symbols` for the next use of their list.
    pub(crate) fn keep_symbols(&self, symbols: ModeSymbols) {
        self.symbols.set(symbols);
    }

    fn derive_mode_symbols(
        &self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
        out: &mut Vec<(TileCdfSelector, u8)>,
    ) -> Result<()> {
        out.clear();
        let refs = self.num_total_refs();
        let max_drl = self.max_drl_bits_minus_1 as usize + 1;
        let (neighbour, mode_ctx) = self.mode_ctx(&self.block(frontier, motion.refs()));
        let new_mv = mode_ctx.new_mv_context;
        if let EncoderMotion::Compound(compound) = motion
            && compound.skip_mode
        {
            drl_symbols(
                out,
                |idx| TileCdfSelector::SkipDrlMode { idx },
                0,
                max_drl,
                compound.ref_mv_idx,
            )?;
            return Ok(());
        }
        let tip = matches!(motion, EncoderMotion::Single(single) if single.tip);
        if self.tip_allowed(frontier) {
            let ctx = neighbour.tip_mode_ctx();
            out.push((TileCdfSelector::TipMode { ctx }, u8::from(tip)));
        } else if tip {
            return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
        }
        if let (true, EncoderMotion::Single(single)) = (tip, motion) {
            let new = single.mode == SINGLE_MODE_NEWMV;
            if !new && single.mode != SINGLE_MODE_NEARMV {
                return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
            }
            out.push((TileCdfSelector::TipPredMode, u8::from(new)));
            let amvd_ctx = neighbour.amvd_ctx(TIP_REF_FRAME);
            if let Some(selector) =
                single_use_amvd_selector(self.enable_adaptive_mvd(), single.mode, amvd_ctx)
            {
                out.push((selector, u8::from(single.use_amvd)));
            } else if single.use_amvd {
                return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
            }
            let selector = |idx| TileCdfSelector::TipDrlMode { idx };
            drl_symbols(out, selector, 0, max_drl, single.ref_mv_idx)?;
            self.precision_symbols(
                out,
                &neighbour,
                new,
                (self.block_precision(motion), single.use_amvd),
            )?;
            return Ok(());
        }
        if self.reads_compound_syntax(frontier).0 {
            let ctx = neighbour.comp_mode_ctx(self.ref_facts.backward());
            let compound = matches!(motion, EncoderMotion::Compound(_));
            out.push((TileCdfSelector::CompMode { ctx }, u8::from(compound)));
        }
        if let (EncoderMotion::Single(_) | EncoderMotion::Warp(_), (ref_frame, _)) =
            (motion, motion.refs())
        {
            let counts = neighbour.ref_counts();
            for ref_idx in 0..refs.saturating_sub(1) {
                let ctx = ref_count_ctx(counts, refs, ref_idx);
                let value = ref_idx == ref_frame as usize;
                out.push((TileCdfSelector::SingleRef { ctx, ref_idx }, u8::from(value)));
                if value {
                    break;
                }
            }
        }
        match motion {
            EncoderMotion::Warp(warp) => {
                self.warp_symbols(out, frontier, (&neighbour, &mode_ctx, max_drl), warp)?;
            }
            EncoderMotion::Single(single) => {
                if self.reads_is_warp(frontier) {
                    let ctx = mode_ctx.warp_mv_count;
                    out.push((TileCdfSelector::IsWarp { ctx }, 0));
                }
                out.push((TileCdfSelector::SingleMode { ctx: new_mv }, single.mode));
                let amvd_ctx = neighbour.amvd_ctx(single.ref_frame);
                if let Some(selector) =
                    single_use_amvd_selector(self.enable_adaptive_mvd(), single.mode, amvd_ctx)
                {
                    out.push((selector, u8::from(single.use_amvd)));
                } else if single.use_amvd {
                    return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
                }
                self.bawp_symbols(out, frontier, single)?;
                if single.bawp.is_some() && single.interintra.is_some() {
                    return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
                }
                if single.bawp.is_none() {
                    self.interintra_symbols(out, frontier, single.interintra)?;
                }
                if single.mode != SINGLE_MODE_GLOBALMV {
                    let selector = |idx| TileCdfSelector::DrlMode { idx, ctx: new_mv };
                    drl_symbols(out, selector, 0, max_drl, single.ref_mv_idx)?;
                }
                self.precision_symbols(
                    out,
                    &neighbour,
                    single.mode == SINGLE_MODE_NEWMV,
                    (self.block_precision(motion), single.use_amvd),
                )?;
            }
            EncoderMotion::Compound(compound) => {
                let refinement = self.compound_refinement(frontier, compound)?;
                self.compound_symbols(
                    out,
                    &neighbour,
                    (
                        &mode_ctx,
                        max_drl,
                        refinement.reads_optflow,
                        self.compound_signals_local_warp(frontier, &mode_ctx, compound),
                    ),
                    compound,
                )?;
            }
            EncoderMotion::Bru { .. } => {}
        }
        Ok(())
    }

    fn compound_symbols(
        &self,
        out: &mut Vec<(TileCdfSelector, u8)>,
        neighbour: &BlockNeighbourContext,
        (mode_ctx, max_drl, reads_optflow, reads_local_warp): (&ModeContext, usize, bool, bool),
        compound: EncoderCompoundMotion,
    ) -> Result<()> {
        let new_mv = mode_ctx.new_mv_context;
        let input = self.compound_input(neighbour.ref_counts(), self.ref_facts.distance_signs()?);
        let target = compound.ref_frames;
        let mut comp_refs = SelectorAnswers(|selector| {
            let value = comp_ref_bit(selector, target);
            out.push((selector, value));
            value
        });
        let pair = compound_reference_pair(input, &mut comp_refs)?;
        let is_joint = self.ref_facts.is_joint_context(pair)?;
        let mut modes = SelectorAnswers(|selector| {
            let value = compound_mode_symbol(selector, compound.y_mode);
            out.push((selector, value));
            value
        });
        let y_mode = compound_y_mode(pair, (new_mv, is_joint), &mut modes);
        if pair != target || y_mode != compound.y_mode {
            return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
        }
        if reads_optflow {
            out.push((
                TileCdfSelector::UseOptflow {
                    ctx: use_optflow_ctx(y_mode),
                },
                u8::from(compound.use_optflow),
            ));
        }
        let amvd_ctx = neighbour.amvd_ctx(pair.0);
        if let Some(selector) = compound_use_amvd_selector(
            self.enable_adaptive_mvd(),
            y_mode,
            compound.use_optflow,
            amvd_ctx,
        ) {
            out.push((selector, u8::from(compound.use_amvd)));
        } else if compound.use_amvd {
            return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
        }
        if reads_local_warp {
            let ctx = neighbour.use_local_warp_ctx();
            out.push((
                TileCdfSelector::UseLocalWarp { ctx },
                u8::from(compound.local_warp),
            ));
        } else if compound.local_warp {
            return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
        }
        if y_mode == CompoundMode::JointNew {
            let (selector, modes) = if compound.use_amvd {
                (
                    TileCdfSelector::JmvdAdaptiveScaleMode,
                    JMVD_AMVD_SCALE_MODES,
                )
            } else {
                (TileCdfSelector::JmvdScaleMode, JMVD_SCALE_MODES)
            };
            if compound.jmvd_scale_mode >= modes {
                return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
            }
            out.push((selector, compound.jmvd_scale_mode));
        }
        let selector = |idx| TileCdfSelector::DrlMode { idx, ctx: new_mv };
        match compound.independent_idx {
            _ if !y_mode.reads_drl_idx() => {}
            Some([first, second]) => {
                drl_symbols(out, selector, 0, max_drl, first)?;
                let min = if pair.0 == pair.1 && y_mode == CompoundMode::NearNear {
                    first + 1
                } else {
                    0
                };
                drl_symbols(out, selector, min, max_drl, second)?;
            }
            None => drl_symbols(out, selector, 0, max_drl, compound.ref_mv_idx)?,
        }
        let precision = self.block_precision(EncoderMotion::Compound(compound));
        self.precision_symbols(
            out,
            neighbour,
            y_mode.has_newmv(),
            (precision, compound.use_amvd),
        )
    }

    /// Whether the decoder reads `use_local_warp` of `compound` (§ 5.20.7.14).
    fn compound_signals_local_warp(
        &self,
        frontier: &DecodeBlockFrontier,
        mode_ctx: &ModeContext,
        compound: EncoderCompoundMotion,
    ) -> bool {
        let Some(inter) = self.core.inter.as_ref() else {
            return false;
        };
        let local = inter
            .frame_enabled_motion_modes
            .is_some_and(|modes| modes[splot_core::headers::frame::LOCALWARP]);
        if !local {
            return false;
        }
        let (n4w, n4h) = block_size4(frontier);
        compound_path::compound_local_warp_signal_allowed(
            CompoundBlockSyntax {
                y_mode: compound.y_mode,
                use_optflow: compound.use_optflow,
                ref_frame0: compound.ref_frames.0,
                ref_frame1: compound.ref_frames.1,
                mv0: MotionVector::ZERO,
                mv1: MotionVector::ZERO,
            },
            n4w,
            n4h,
            effective_force_integer_mv(&self.core),
            inter.opfl_refine_type.unwrap_or(0),
            local,
            || [mode_ctx.warp_sample_found, mode_ctx.warp_sample_found1],
        )
    }

    /// The parse record of `compound` with its resolved refinement,
    /// and its blend.
    pub(super) fn compound_syntax(
        &self,
        refinement: &CompoundRefinement,
        compound: EncoderCompoundMotion,
    ) -> Result<(CompoundMotionSyntax, mc::CompoundBlend)> {
        let (ref0, ref1) = compound.ref_frames;
        let syntax = CompoundMotionSyntax {
            y_mode: compound.y_mode,
            ref_frame1: ref1,
            skip_mode: compound.skip_mode,
            use_optflow: refinement.use_optflow,
            local_warp: compound.local_warp,
            ref_mv_idx: compound.ref_mv_idx as u8,
            independent_idx: compound.independent_idx.map(|idx| idx.map(|i| i as u8)),
            mvd: compound.mvd,
            joint: (compound.y_mode == CompoundMode::JointNew)
                .then(|| self.joint_projection(compound.ref_frames))
                .transpose()?,
            jmvd_scale_mode: compound.jmvd_scale_mode,
            temporal_allowed: compound.skip_mode || ref0 != ref1,
            temporal_first: if compound.skip_mode {
                [false; 2]
            } else {
                [self.temporal_first(ref0), self.temporal_first(ref1)]
            },
            use_refinemv: refinement.use_refinemv(),
            refinemv_switchable: refinement.refinemv_switchable,
        };
        Ok((
            syntax,
            compound_warp_blend(refinement.blend, compound.local_warp, compound.y_mode),
        ))
    }

    fn joint_projection(
        &self,
        (ref0, ref1): (i8, i8),
    ) -> Result<resolve::CompoundJointMvProjection> {
        compound_joint_mv_projection(&self.ref_facts, ref0, ref1)
    }

    pub(crate) fn joint_projection_hints(
        &self,
        refs: (i8, i8),
        header_state: &splot_core::headers::frame::ReferenceHeaderState,
    ) -> Result<(usize, i8, i8)> {
        let base_list = usize::from(self.joint_base_list(refs)?);
        let cur_hint = self.core.display_order_hint().unwrap_or(0) as i64;
        let Some(ref_idx) = self.core.inter.as_ref().map(|i| &i.ref_frame_idx) else {
            return Ok((base_list, 0, 0));
        };
        let ref_hint = |idx: i8| {
            usize::try_from(idx)
                .ok()
                .and_then(|i| ref_idx.get(i))
                .and_then(|&slot| header_state.slot_facts_or_default(slot as usize))
                .map_or(splot_core::headers::frame::RESTRICTED_ORDER_HINT, |f| {
                    f.order_hint
                })
        };
        let rel = |hint: u32| -> (bool, i32) {
            if hint == splot_core::headers::frame::RESTRICTED_ORDER_HINT {
                (true, -127)
            } else {
                (false, (hint as i64 - cur_hint).clamp(-127, 127) as i32)
            }
        };
        let (r0_rest, d0_raw) = rel(ref_hint(refs.0));
        let (r1_rest, d1_raw) = rel(ref_hint(refs.1));
        let abs0 = if r0_rest { 127 } else { d0_raw.abs() };
        let abs1 = if r1_rest { 127 } else { d1_raw.abs() };
        let (first_dist, second_dist) = if base_list == 0 {
            (abs0, abs1)
        } else {
            (abs1, abs0)
        };
        let cur_to_r = |rest: bool, r_minus_cur: i32| if rest { 127 } else { -r_minus_cur };
        let same_side = (cur_to_r(r0_rest, d0_raw) <= 0) == (cur_to_r(r1_rest, d1_raw) <= 0);
        let signed_second = if same_side { second_dist } else { -second_dist };
        Ok((
            base_list,
            first_dist.clamp(0, 127) as i8,
            signed_second.clamp(-127, 127) as i8,
        ))
    }

    fn compound_input(
        &self,
        ref_counts: u32,
        ref_distance_nonnegative: [bool; 7],
    ) -> CompoundParseInput {
        let refs = self.num_total_refs();
        CompoundParseInput {
            num_total_refs: refs,
            num_same_ref_compound: self
                .num_same_ref_compound
                .min(u8::try_from(refs).unwrap_or(u8::MAX)),
            ref_counts,
            ref_distance_nonnegative,
        }
    }
}

/// Answers each element as the value its selector maps to.
struct SelectorAnswers<F>(F);

impl<F: FnMut(TileCdfSelector) -> u8> InterModeSymbols for SelectorAnswers<F> {
    fn comp_ref0(&mut self, ctx: usize, ref_idx: usize) -> u8 {
        self.0(TileCdfSelector::CompRef0 { ctx, ref_idx })
    }

    fn comp_ref1(&mut self, ctx: usize, bit_type: usize, ref_idx: usize) -> u8 {
        self.0(TileCdfSelector::CompRef1 {
            ctx,
            bit_type,
            ref_idx,
        })
    }

    fn is_joint(&mut self, ctx: usize) -> u8 {
        self.0(TileCdfSelector::IsJoint { ctx })
    }

    fn compound_mode_same_refs(&mut self, ctx: usize) -> u8 {
        self.0(TileCdfSelector::CompoundModeSameRefs { ctx })
    }

    fn compound_mode_non_joint(&mut self, ctx: usize) -> u8 {
        self.0(TileCdfSelector::CompoundModeNonJoint { ctx })
    }

    fn use_most_probable_precision(&mut self, ctx: usize) -> u8 {
        self.0(TileCdfSelector::UseMostProbablePrecision { ctx })
    }

    fn pb_mv_precision(&mut self, ctx: usize, frame_ctx: usize) -> u8 {
        self.0(TileCdfSelector::PbMvPrecision { ctx, frame_ctx })
    }
}

/// Whether the § 5.20.7.11 walk of `input` can end on `pair`.
fn codes_pair(input: CompoundParseInput, pair: (i8, i8)) -> bool {
    compound_reference_pair(
        input,
        &mut SelectorAnswers(|selector| comp_ref_bit(selector, pair)),
    )
    .is_ok_and(|coded| coded == pair)
}

/// The `comp_ref` value that keeps the § 5.20.7.11 walk on `pair`.
fn comp_ref_bit(selector: TileCdfSelector, pair: (i8, i8)) -> u8 {
    let chosen = match selector {
        TileCdfSelector::CompRef0 { ref_idx, .. } => ref_idx == pair.0 as usize,
        TileCdfSelector::CompRef1 { ref_idx, .. } => ref_idx == pair.1 as usize,
        _ => false,
    };
    u8::from(chosen)
}

/// The `is_joint` or `compound_mode` value that reads as `y_mode`.
fn compound_mode_symbol(selector: TileCdfSelector, y_mode: CompoundMode) -> u8 {
    match selector {
        TileCdfSelector::IsJoint { .. } => u8::from(y_mode == CompoundMode::JointNew),
        TileCdfSelector::CompoundModeSameRefs { .. } => (0..4)
            .find(|&v| same_refs_compound_mode(v) == y_mode)
            .unwrap_or(0),
        _ => (0..5)
            .find(|&v| non_joint_compound_mode(v) == y_mode)
            .unwrap_or(0),
    }
}

/// The `drl_mode` symbols that read `value` from index `min` on, below `max`
/// (`read_drl_idx`).
pub(super) fn drl_symbols(
    out: &mut Vec<(TileCdfSelector, u8)>,
    selector: impl Fn(usize) -> TileCdfSelector,
    min: usize,
    max: usize,
    value: usize,
) -> Result<()> {
    let first = min.min(max);
    if value < first || value > max {
        return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
    }
    for idx in first..max {
        let more = value > idx;
        out.push((selector(idx.min(2)), u8::from(more)));
        if !more {
            break;
        }
    }
    Ok(())
}
