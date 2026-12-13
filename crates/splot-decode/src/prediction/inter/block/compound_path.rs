// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::symbol::SymbolDecoder;
use splot_recon::wedge_mask_unit;

use super::super::CompoundOrderHint;
use super::super::compound::{
    CompoundMode, CompoundParseInput, read_compound_mode_syntax, read_compound_reference_pair,
};
use super::super::find_mv_stack::TemporalMotionBlock;
use super::super::mv_scaling::PlaneScaling;
use super::super::read_mv::apply_inter_mvd_sign_pair;
use super::temporal::MotionTarget;
use super::temporal::temporal_ref_order_hint;
use super::warp::mvd_sign_derivation_block_scope_allowed;
use super::*;
use crate::bitstream::tile_payload::{TileCdfSelector, TileCdfSubset, read_row, row_at};
use splot_recon::PlaneSize;

const REFINE_SWITCHABLE: u32 = 1;
const REFINE_ALL: u32 = 2;
const MV_PROJECTION_DIV_MULT: [i32; 32] = [
    0, 16384, 8192, 5461, 4096, 3276, 2730, 2340, 2048, 1820, 1638, 1489, 1365, 1260, 1170, 1092,
    1024, 963, 910, 862, 819, 780, 744, 712, 682, 655, 630, 606, 585, 564, 546, 528,
];
const FACT_REFS: usize = 8;

#[derive(Clone, Copy, Debug)]
enum RefFactError {
    List,
    Slot { slot: usize, slot_count: usize },
}

#[derive(Clone, Copy, Debug)]
struct RefFact {
    hint: core::result::Result<CompoundOrderHint, RefFactError>,
    dims: core::result::Result<(u32, u32), RefFactError>,
    temporal_hint: Option<i32>,
    bawp_hint: i32,
    abs_dist: i32,
    scaled: Option<bool>,
    scalings: Option<[PlaneScaling; 2]>,
}

/// The frame-constant reference facts every block derived per block before: order hints, distances and sizes of the logical references, looked up once per frame.
#[derive(Clone, Copy, Debug)]
pub struct FrameRefFacts {
    current_order_hint: u32,
    current: CompoundOrderHint,
    frame_size: Option<(u32, u32)>,
    switch: bool,
    list_len: usize,
    raw_order_hints: [Option<u32>; FACT_REFS],
    refs: [RefFact; FACT_REFS],
    absent: RefFact,
    backward: [bool; FACT_REFS],
    distance_signs: core::result::Result<[bool; 7], RefFactError>,
    furthest_future: core::result::Result<Option<i8>, i8>,
}

impl FrameRefFacts {
    pub fn new(
        core: &FrameHeaderCore,
        reference: &ReferenceMetadata,
        ref_frame_idx: &[u32],
        num_total_refs: usize,
    ) -> Self {
        Self::from_parts(
            core.frame_size.map(|size| (size.width, size.height)),
            core.frame_type == Some(FrameType::Switch),
            core.display_order_hint().unwrap_or(0),
            reference,
            ref_frame_idx,
            num_total_refs,
        )
    }

    fn from_parts(
        frame_size: Option<(u32, u32)>,
        switch: bool,
        current_order_hint: u32,
        reference: &ReferenceMetadata,
        ref_frame_idx: &[u32],
        num_total_refs: usize,
    ) -> Self {
        let current = CompoundOrderHint::current(current_order_hint);
        let slot_count = reference.header_state.active_len();
        let slot_facts = |slot: usize| {
            reference
                .header_state
                .slot_facts_or_default(slot)
                .ok_or(RefFactError::Slot { slot, slot_count })
        };
        let frame = frame_size.and_then(|(w, h)| PlaneSize::new(w as usize, h as usize).ok());
        let fact = |index: usize| {
            let slot = ref_frame_idx.get(index).map(|&slot| slot as usize);
            let facts = slot.ok_or(RefFactError::List).and_then(slot_facts);
            let hint = facts.map(|f| CompoundOrderHint::reference(f.order_hint));
            let dims = facts.map(|f| (f.width, f.height));
            let raw_hint = |slot: usize| {
                reference
                    .header_state
                    .slot_facts_or_default(slot)
                    .map(|f| i32::try_from(f.order_hint).unwrap_or(i32::MAX))
            };
            RefFact {
                hint,
                abs_dist: hint.map_or(0, |hint| current.relative_dist(hint).abs()),
                scaled: frame_size
                    .zip(dims.ok())
                    .map(|((frame_w, frame_h), (w, h))| {
                        super::super::mv_scaling::reference_is_scaled(
                            w as i32,
                            h as i32,
                            frame_w as i32,
                            frame_h as i32,
                        )
                    }),
                dims,
                temporal_hint: slot.and_then(raw_hint),
                bawp_hint: raw_hint(slot.unwrap_or(0)).unwrap_or(0),
                scalings: slot
                    .and_then(|slot| reference.frame_info(slot as u32))
                    .zip(frame)
                    .map(|(info, frame)| PlaneScaling::of_reference_planes(info, frame)),
            }
        };
        let refs = core::array::from_fn(fact);
        let backward = core::array::from_fn(|index: usize| {
            ref_frame_idx
                .get(index)
                .and_then(|&slot| reference.header_state.slot_facts_or_default(slot as usize))
                .is_some_and(|f| {
                    CompoundOrderHint::reference(f.order_hint).frame_distance_from(current) < 0
                })
        });
        let mut distance_signs = Ok([true; 7]);
        for index in 0..num_total_refs.min(7) {
            let sign = ref_frame_idx
                .get(index)
                .ok_or(RefFactError::List)
                .and_then(|&slot| slot_facts(slot as usize))
                .map(|f| {
                    CompoundOrderHint::reference(f.order_hint).frame_distance_from(current) >= 0
                });
            match (sign, &mut distance_signs) {
                (Ok(sign), Ok(signs)) => signs[index] = sign,
                (Err(error), Ok(_)) => distance_signs = Err(error),
                (_, Err(_)) => {}
            }
        }
        let mut furthest_future = Ok(None::<(i64, i8)>);
        for index in 0..num_total_refs {
            let Ok(best) = furthest_future else { break };
            let Some(Ok(hint)) = refs.get(index).map(|fact: &RefFact| fact.hint) else {
                furthest_future = Err(index as i8);
                break;
            };
            let CompoundOrderHint::Value(order_hint) = hint else {
                continue;
            };
            if hint.relative_dist(current) > 0
                && best.is_none_or(|(best_order_hint, _)| order_hint > best_order_hint)
            {
                furthest_future = Ok(Some((order_hint, index as i8)));
            }
        }
        let raw_order_hints = core::array::from_fn(|index| {
            ref_frame_idx
                .get(index)
                .and_then(|&slot| reference.header_state.slot_facts_or_default(slot as usize))
                .map(|f| f.order_hint)
        });
        Self {
            current_order_hint,
            current,
            frame_size,
            switch,
            list_len: ref_frame_idx.len(),
            raw_order_hints,
            refs,
            absent: fact(usize::MAX),
            backward,
            distance_signs,
            furthest_future: furthest_future.map(|best| best.map(|(_, index)| index)),
        }
    }

    #[inline]
    pub(super) fn raw_order_hint(&self, ref_frame: i8) -> Option<u32> {
        usize::try_from(ref_frame)
            .ok()
            .and_then(|idx| self.raw_order_hints.get(idx).copied().flatten())
    }

    fn error(&self, index: i8, error: RefFactError) -> crate::error::DecodeError {
        match error {
            RefFactError::List => crate::DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                index,
                list_len: self.list_len,
            }
            .into(),
            RefFactError::Slot { slot, slot_count } => {
                crate::DecodeReferenceStateError::SlotOutOfRange { slot, slot_count }.into()
            }
        }
    }

    fn fact(&self, index: i8) -> &RefFact {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.refs.get(index))
            .unwrap_or(&self.absent)
    }

    fn hint(&self, index: i8) -> Result<CompoundOrderHint> {
        self.fact(index)
            .hint
            .map_err(|error| self.error(index, error))
    }

    pub(super) fn scaled(&self, ref_frame: i8) -> Result<bool> {
        let fact = self.fact(ref_frame);
        match (fact.scaled, fact.dims) {
            (Some(scaled), _) => Ok(scaled),
            (None, Err(error)) if self.frame_size.is_some() => Err(self.error(ref_frame, error)),
            (None, _) => Err(DecodeHeaderStateError::MissingFrameSize.into()),
        }
    }

    /// § 5.20.7.14 `is_scaled( ref_frame, 1 )`: a restricted reference counts as scaled.
    pub fn scaled_or_restricted(&self, ref_frame: i8) -> Result<bool> {
        Ok(self.hint(ref_frame)?.is_restricted() || self.scaled(ref_frame)?)
    }

    /// The per-frame § 7.13.3.18 scalings of `ref_frame`, `None` when the frame has no size or the reference no frame.
    pub fn scalings(&self, ref_frame: i8) -> Option<&[PlaneScaling; 2]> {
        self.fact(ref_frame).scalings.as_ref()
    }

    /// Whether `ref_frame` lies within the temporal-first distance.
    pub fn temporal_near(&self, ref_frame: i8) -> bool {
        self.fact(ref_frame).temporal_hint.is_some_and(|hint| {
            super::super::get_relative_dist(self.current_order_hint as i32, hint).abs() <= 2
        })
    }

    /// `bawp` with the § 7.13.3.25 `ref_dist_gt4` of `ref_frame0`.
    pub fn bawp_with_ref_distance(&self, bawp: BawpSyntax, ref_frame0: i8) -> BawpSyntax {
        if !bawp.enabled {
            return bawp;
        }
        BawpSyntax {
            ref_dist_gt4: super::super::get_relative_dist(
                self.fact(ref_frame0).bawp_hint,
                self.current_order_hint as i32,
            )
            .abs()
                > 4,
            ..bawp
        }
    }

    fn size(&self, index: i8) -> Result<(CompoundOrderHint, u32, u32)> {
        let fact = self.fact(index);
        let sized = fact.hint.and_then(|hint| Ok((hint, fact.dims?)));
        let (hint, (width, height)) = sized.map_err(|error| self.error(index, error))?;
        Ok((hint, width, height))
    }

    fn sized_pair(
        &self,
        ref_frame0: i8,
        ref_frame1: i8,
    ) -> Result<Option<(CompoundOrderHint, CompoundOrderHint)>> {
        if self.switch {
            return Ok(None);
        }
        let (width, height) = self
            .frame_size
            .ok_or(DecodeHeaderStateError::MissingFrameSize)?;
        let (ref0, ref1) = (self.size(ref_frame0)?, self.size(ref_frame1)?);
        let full = |(hint, w, h): (CompoundOrderHint, u32, u32)| {
            !hint.is_restricted() && w == width && h == height
        };
        Ok((full(ref0) && full(ref1)).then_some((ref0.0, ref1.0)))
    }

    /// The § 5.20.7.4 per-reference distance signs.
    pub fn distance_signs(&self) -> Result<[bool; 7]> {
        self.distance_signs.map_err(|error| match error {
            RefFactError::List => DecodeHeaderStateError::InvalidInterReferenceMap.into(),
            error @ RefFactError::Slot { .. } => self.error(0, error),
        })
    }

    /// The § 8.3.2 `compound_is_joint` context of a compound pair.
    pub fn is_joint_context(&self, (ref_frame0, ref_frame1): (i8, i8)) -> Result<usize> {
        Ok(super::super::compound_is_joint_context_from_order_hints(
            self.hint(ref_frame0)?,
            self.hint(ref_frame1)?,
            self.current,
        ))
    }

    /// Per logical reference: whether it lies after the current frame.
    pub const fn backward(&self) -> &[bool; FACT_REFS] {
        &self.backward
    }

    fn furthest_future_ref(&self) -> Result<Option<i8>> {
        self.furthest_future
            .or_else(|index| self.hint(index).map(|_| None))
    }
}

pub(super) fn read_reference_mode(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    neighbour_ctx: &BlockNeighbourContext,
    facts: &FrameRefFacts,
) -> bool {
    let ctx = neighbour_ctx.comp_mode_ctx(facts.backward());
    read_row(symbols, row_at(cdfs.block_rows_mut().comp_mode(), ctx)) != 0
}

#[expect(clippy::too_many_arguments)]
pub(super) fn decode_compound_inter_block(
    work_unit: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    sink: &mut super::InterLeafSink<'_>,
    frontier: &DecodeBlockFrontier,
    block_ctx: &mut MvBlockContext,
    neighbour_ctx: &BlockNeighbourContext,
    leaf: (u8, u8, u32),
    n4w: usize,
    n4h: usize,
) -> Result<u32> {
    let super::InterLeafSink {
        sequence,
        core,
        params,
        tile_offset,
        ..
    } = *sink;
    let tile::TileWalkParams {
        tip_ref_pair,
        ref ref_facts,
        num_total_refs,
        num_same_ref_compound,
        max_drl_bits_minus_1,
        temporal_first_frame,
        enable_adaptive_mvd,
        frame_interpolation_filter,
        force_integer_mv,
        ..
    } = *params;
    let facts = ref_facts;
    let opfl_refine_type = core
        .inter
        .as_ref()
        .and_then(|inter| inter.opfl_refine_type)
        .ok_or(DecodeHeaderStateError::IncompleteInterFrameTools)?;
    let enable_refinemv = sequence
        .inter
        .as_ref()
        .ok_or(DecodeHeaderStateError::IncompleteInterFrameTools)?
        .enable_refinemv;
    let cdfs = work_unit.cdf_mut().tile_cdfs_mut();
    let ref_distance_nonnegative = facts.distance_signs()?;
    let pair = read_compound_reference_pair(
        cdfs,
        symbols,
        CompoundParseInput {
            num_total_refs,
            num_same_ref_compound,
            ref_counts: neighbour_ctx.ref_counts(),
            ref_distance_nonnegative,
        },
    )?;
    let compound_is_joint_ctx = facts.is_joint_context(pair)?;
    block_ctx.ref_frame0 = pair.0;
    block_ctx.ref_frame1 = Some(pair.1);
    let new_mv_context = new_mv_ctx_from_neighbours(block_ctx, tip_ref_pair, neighbour_ctx);
    let mut compound =
        read_compound_mode_syntax(cdfs, symbols, pair, new_mv_context, compound_is_joint_ctx);
    if compound_switchable_opfl_reachable(opfl_refine_type, facts, compound, n4w, n4h)? {
        compound.use_optflow = read_compound_use_optflow_syntax(cdfs, symbols, compound.y_mode);
    }
    let use_amvd = read_compound_use_amvd_syntax(
        cdfs,
        symbols,
        enable_adaptive_mvd,
        compound.y_mode,
        compound.use_optflow,
        neighbour_ctx.amvd_ctx(compound.ref_frame0),
        tile_offset,
    )?;
    let frame_modes = core
        .inter
        .as_ref()
        .and_then(|inter| inter.frame_enabled_motion_modes)
        .unwrap_or([false; splot_core::headers::frame::MOTION_MODES]);
    let signal_local_warp = compound_local_warp_signal_allowed(
        compound,
        n4w,
        n4h,
        force_integer_mv,
        opfl_refine_type,
        frame_modes[splot_core::headers::frame::LOCALWARP],
        || {
            let warp = warp_ctx_from_neighbours(sink.mv_grid, block_ctx, neighbour_ctx);
            [warp.warp_sample_found, warp.warp_sample_found1]
        },
    );
    let local_warp =
        read_compound_motion_mode_syntax(cdfs, symbols, signal_local_warp, neighbour_ctx);
    let jmvd_scale_mode =
        read_compound_jmvd_scale_mode_syntax(cdfs, symbols, compound.y_mode, use_amvd);
    let mut ref_mv_idx = 0;
    let mut ref_mv_idx0 = 0;
    let mut ref_mv_idx1 = 0;
    let second_drl = compound_reads_second_drl(compound);
    if compound.y_mode.reads_drl_idx() {
        if second_drl {
            ref_mv_idx0 = read_drl_idx(cdfs, symbols, new_mv_context, max_drl_bits_minus_1);
            let second_min_idx = if compound.ref_frame0 == compound.ref_frame1
                && compound.y_mode == CompoundMode::NearNear
            {
                ref_mv_idx0.saturating_add(1)
            } else {
                0
            };
            ref_mv_idx1 = read_drl_idx_from(
                cdfs,
                symbols,
                new_mv_context,
                max_drl_bits_minus_1,
                second_min_idx,
            );
        } else {
            ref_mv_idx = read_drl_idx(cdfs, symbols, new_mv_context, max_drl_bits_minus_1);
        }
    }
    let frame_mv_config = params.mv_config(core)?;
    let precision = read_block_mv_precision_syntax(
        cdfs,
        symbols,
        params.per_block_mv_precision,
        neighbour_ctx,
        frame_mv_config.precision(),
        compound.y_mode.has_newmv(),
        use_amvd,
    )?;
    let joint = (compound.y_mode == CompoundMode::JointNew)
        .then(|| compound_joint_mv_projection(facts, compound.ref_frame0, compound.ref_frame1))
        .transpose()?;
    let mvd = read_compound_mvd_syntax(
        cdfs,
        symbols,
        CompoundMvdInput {
            y_mode: compound.y_mode,
            use_amvd,
            ref_mv_idx,
            precision,
            mvd_sign_derive: params.mvd_sign_derive,
            motion_mode: if local_warp {
                MotionMode::LocalWarp
            } else {
                MotionMode::Simple
            },
        },
        tile_offset,
    )?;
    let refinemv_switchable = compound_refinemv_is_switchable(compound, opfl_refine_type);
    let refinemv_signalled = if !local_warp
        && compound_refinemv_reachable(
            enable_refinemv,
            opfl_refine_type,
            facts,
            compound,
            n4w,
            n4h,
        )? {
        if refinemv_switchable {
            read_compound_use_refinemv_syntax(cdfs, symbols, compound.y_mode, compound.use_optflow)
        } else {
            true
        }
    } else {
        false
    };
    let compound_blend_tools = CompoundBlendToolConfig::from_sequence(sequence);
    let mut blend_input = CompoundBlendInput {
        use_optflow: compound.use_optflow,
        joint_amvd: compound.y_mode == CompoundMode::JointNew && use_amvd,
        switchable_refinemv_on: refinemv_signalled && refinemv_switchable,
        n4w,
        n4h,
        block_size_index: frontier.b_size.index(),
        comp_group_idx_ctx: 0,
    };
    if compound_reads_group_idx(compound_blend_tools, blend_input) {
        blend_input.comp_group_idx_ctx = compound_group_idx_context(
            neighbour_ctx,
            facts,
            compound.ref_frame0,
            compound.ref_frame1,
        )?;
    }
    let compound_blend = read_compound_blend_syntax(
        cdfs,
        symbols,
        compound_blend_tools,
        blend_input,
        tile_offset,
    )?;
    let use_refinemv = compound_refinemv_active_after_blend(refinemv_signalled, compound_blend);
    let compound_blend = read_compound_cwp_syntax(
        cdfs,
        symbols,
        CompoundCwpContext { sequence, facts },
        CompoundCwpInput {
            y_mode: compound.y_mode,
            jmvd_scale_mode,
            use_optflow: compound.use_optflow,
            use_refinemv,
            motion_simple: !local_warp,
            ref_frame0: compound.ref_frame0,
            ref_frame1: compound.ref_frame1,
            blend: compound_blend,
        },
    )?;
    let compound_blend = compound_warp_blend(compound_blend, local_warp, compound.y_mode);
    if compound_all_opfl_reachable(opfl_refine_type, facts, compound, n4w, n4h, compound_blend)? {
        compound.use_optflow = true;
    }
    let interp = resolve_compound_interp_filter(
        cdfs,
        symbols,
        frame_interpolation_filter,
        compound.use_optflow || refinemv_signalled,
        compound_needs_interp_filter(n4w, n4h, compound.y_mode, local_warp),
        neighbour_ctx.interp_filter_ctx(compound.ref_frame0, true),
    )?;
    let temporal_allowed = compound.ref_frame0 != compound.ref_frame1;
    let temporal_first = |ref_frame| temporal_first_frame && facts.temporal_near(ref_frame);
    let motion = CompoundMotionSyntax {
        y_mode: compound.y_mode,
        ref_frame1: compound.ref_frame1,
        skip_mode: false,
        use_optflow: compound.use_optflow,
        local_warp,
        ref_mv_idx: ref_mv_idx as u8,
        independent_idx: second_drl.then_some([ref_mv_idx0 as u8, ref_mv_idx1 as u8]),
        mvd,
        joint,
        jmvd_scale_mode,
        temporal_allowed,
        temporal_first: [
            temporal_first(compound.ref_frame0),
            temporal_first(compound.ref_frame1),
        ],
        use_refinemv,
        refinemv_switchable,
    };
    let optflow_distances = compound_optflow_distances(facts, compound.ref_frame0, &motion)?;
    super::finish_inter_leaf(
        work_unit,
        symbols,
        sink,
        frontier,
        InterBlockSyntax {
            motion: InterMotionSyntax::Compound(motion),
            interp,
            precision,
            skip: leaf.0 == 1,
            use_amvd,
            tip_size_16x16: false,
            blend: compound_blend,
        },
        super::deferred_recon::ParsedInterBlock {
            ref_frame0: compound.ref_frame0,
            optflow_distances,
            ..Default::default()
        },
        compound_deblock_sub_pu_size(
            motion.use_optflow,
            motion.use_refinemv,
            n4w * MI_SIZE,
            n4h * MI_SIZE,
        ),
        (n4w, n4h),
        leaf,
    )
}

fn resolve_compound_interp_filter(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    frame_interpolation_filter: FrameInterpolationFilter,
    force_sharp: bool,
    needs_interp_filter: bool,
    ctx: usize,
) -> Result<ReconInterpolationFilter> {
    if force_sharp {
        return Ok(ReconInterpolationFilter::EightTapSharp);
    }
    resolve_interp_filter(
        cdfs,
        symbols,
        frame_interpolation_filter,
        needs_interp_filter,
        ctx,
    )
}

/// The signed order-hint distances of an optical-flow compound block `motion` over `ref_frame0` to its two references; `None` without optical flow.
pub fn compound_optflow_distances(
    facts: &FrameRefFacts,
    ref_frame0: i8,
    motion: &CompoundMotionSyntax,
) -> Result<Option<[i32; 2]>> {
    if !motion.use_optflow {
        return Ok(None);
    }
    Ok(facts
        .sized_pair(ref_frame0, motion.ref_frame1)?
        .map(|(ref0, ref1)| {
            [
                facts.current.relative_dist(ref0),
                facts.current.relative_dist(ref1),
            ]
        }))
}

pub fn compound_needs_interp_filter(
    n4w: usize,
    n4h: usize,
    y_mode: CompoundMode,
    local_warp: bool,
) -> bool {
    !local_warp && (n4w < 2 || n4h < 2 || y_mode != CompoundMode::GlobalGlobal)
}

pub fn compound_local_warp_signal_allowed(
    compound: super::super::compound::CompoundBlockSyntax,
    n4w: usize,
    n4h: usize,
    force_integer_mv: bool,
    opfl_refine_type: u32,
    local_warp_enabled: bool,
    warp_sample_found: impl FnOnce() -> [bool; 2],
) -> bool {
    compound.y_mode == CompoundMode::NewNew
        && compound.ref_frame0 != compound.ref_frame1
        && n4w >= 2
        && n4h >= 2
        && !force_integer_mv
        && !compound.use_optflow
        && opfl_refine_type != REFINE_ALL
        && local_warp_enabled
        && warp_sample_found() == [true; 2]
}

pub(super) fn compound_local_warp_models(
    mv_grid: &NeighbourMvGrid,
    block_ctx: &MvBlockContext,
    ref_frame1: i8,
    mv0: MotionVector,
    mv1: MotionVector,
) -> Result<[Option<[i32; 6]>; 2]> {
    let model0 = compound_ref_warp_model(mv_grid, block_ctx, block_ctx.ref_frame0, mv0)?;
    let model1 = compound_ref_warp_model(mv_grid, block_ctx, ref_frame1, mv1)?;
    Ok([model0, model1])
}

fn compound_ref_warp_model(
    mv_grid: &NeighbourMvGrid,
    block_ctx: &MvBlockContext,
    target_ref: i8,
    mv: MotionVector,
) -> Result<Option<[i32; 6]>> {
    let samples = super::super::find_mv_stack::find_warp_samples(mv_grid, block_ctx, target_ref);
    if samples.is_empty() {
        return Ok(None);
    }
    let MvBlockContext {
        mi_row,
        mi_col,
        bw4,
        bh4,
        ..
    } = *block_ctx;
    Ok(Some(local_warp_estimation(
        &samples, mv, mi_row, mi_col, bw4, bh4,
    )?))
}

/// AV2 § 7.13.3.14: compound LOCALWARP (`compoundWarp = 1`) and `GLOBAL_GLOBALMV` disable the implicit-mask average branch, so COMPOUND_AVERAGE collapses to the plain weighted average; wedge and diff-weighted blends are unaffected.
pub fn compound_warp_blend(
    blend: mc::CompoundBlend,
    local_warp: bool,
    y_mode: CompoundMode,
) -> mc::CompoundBlend {
    if !local_warp && y_mode != CompoundMode::GlobalGlobal {
        return blend;
    }
    match blend {
        mc::CompoundBlend::Average { cwp_weight, .. } => {
            mc::CompoundBlend::average_with_implicit_mask(false).average_with_cwp_weight(cwp_weight)
        }
        other => other,
    }
}

fn read_compound_motion_mode_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    signal_local_warp: bool,
    neighbour_ctx: &BlockNeighbourContext,
) -> bool {
    let rows = cdfs.block_rows_mut().use_local_warp();
    signal_local_warp && read_row(symbols, row_at(rows, neighbour_ctx.use_local_warp_ctx())) != 0
}

#[derive(Clone, Copy)]
struct CompoundMvdInput {
    y_mode: CompoundMode,
    use_amvd: bool,
    ref_mv_idx: usize,
    precision: BlockPrecisionRecord,
    mvd_sign_derive: bool,
    motion_mode: MotionMode,
}

fn read_compound_mvd_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    input: CompoundMvdInput,
    tile_offset: ByteOffset,
) -> Result<[MotionVector; 2]> {
    if !input.y_mode.has_newmv() {
        return Ok([MotionVector::ZERO; 2]);
    }
    let config = MvReadConfig::inter(input.precision.mv_precision);
    let threshold = input.y_mode.mvd_sign_derivation_threshold();
    let derive_sign =
        mvd_sign_derivation_block_scope_allowed(input.motion_mode, false, Some(input.ref_mv_idx))
            && inter_mvd_sign_derivation_allowed(
                input.mvd_sign_derive,
                SINGLE_MODE_NEWMV,
                input.use_amvd,
                config,
            );
    match input.y_mode {
        CompoundMode::NearNew | CompoundMode::NewNear => {
            let magnitude =
                read_compound_mvd_magnitude(cdfs, symbols, input.use_amvd, config, tile_offset)?;
            let diff =
                apply_inter_mvd_signs(magnitude, symbols, tile_offset, config, false, threshold)?;
            let mut mvd = [MotionVector::ZERO; 2];
            mvd[usize::from(input.y_mode == CompoundMode::NearNew)] = diff;
            Ok(mvd)
        }
        CompoundMode::JointNew => {
            let magnitude =
                read_compound_mvd_magnitude(cdfs, symbols, input.use_amvd, config, tile_offset)?;
            let diff = apply_inter_mvd_signs(
                magnitude,
                symbols,
                tile_offset,
                config,
                derive_sign,
                threshold,
            )?;
            Ok([diff, MotionVector::ZERO])
        }
        CompoundMode::NewNew => {
            let magnitude0 =
                read_compound_mvd_magnitude(cdfs, symbols, input.use_amvd, config, tile_offset)?;
            let magnitude1 =
                read_compound_mvd_magnitude(cdfs, symbols, input.use_amvd, config, tile_offset)?;
            let (diff0, diff1) = apply_inter_mvd_sign_pair(
                magnitude0,
                magnitude1,
                symbols,
                tile_offset,
                config,
                derive_sign,
                threshold,
            )?;
            Ok([diff0, diff1])
        }
        CompoundMode::NearNear | CompoundMode::GlobalGlobal => Ok([MotionVector::ZERO; 2]),
    }
}

fn read_compound_mvd_magnitude(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    use_amvd: bool,
    config: MvReadConfig,
    tile_offset: ByteOffset,
) -> Result<MotionVector> {
    if use_amvd {
        read_newmv_amvd_block_mvd(cdfs, symbols, tile_offset)
    } else {
        read_newmv_block_mvd_magnitude(cdfs, symbols, tile_offset, config)
    }
}

pub const fn compound_deblock_sub_pu_size(
    use_optflow: bool,
    use_refinemv: bool,
    luma_width: usize,
    luma_height: usize,
) -> Option<crate::filters::deblock::DeblockSubPuSize> {
    if use_optflow {
        let size = super::super::mc::optflow_unit_size(luma_width, luma_height);
        Some(crate::filters::deblock::DeblockSubPuSize::square(size))
    } else if use_refinemv {
        Some(crate::filters::deblock::DeblockSubPuSize::new(
            if luma_width < 16 { luma_width } else { 16 },
            if luma_height < 16 { luma_height } else { 16 },
        ))
    } else {
        None
    }
}

#[expect(clippy::too_many_arguments)]
pub fn append_compound_temporal_motion(
    backend: splot_core::simd::SimdBackend,
    records: &mut Vec<TemporalMotionBlock>,
    reference: &ReferenceMetadata,
    ref_frame_idx: &[u32],
    placed: &PlacedInterBlock,
    motion: Option<&mc::RefinedUnits>,
    mi_rows: usize,
    mi_cols: usize,
    current_order_hint: u32,
) -> Result<()> {
    write_compound_motion(
        backend,
        &mut MotionTarget::Buffered(records),
        (reference, ref_frame_idx),
        placed,
        motion,
        (mi_rows, mi_cols),
        current_order_hint,
    )
}

pub(super) fn write_compound_motion(
    backend: splot_core::simd::SimdBackend,
    target: &mut MotionTarget<'_>,
    (reference, ref_frame_idx): (&ReferenceMetadata, &[u32]),
    placed: &PlacedInterBlock,
    motion: Option<&mc::RefinedUnits>,
    (mi_rows, mi_cols): (usize, usize),
    current_order_hint: u32,
) -> Result<()> {
    let block = &placed.block;
    let Some(ref_frame1) = block.ref_frame1 else {
        return Err(DecodeHeaderStateError::InvalidInterBlockModeState.into());
    };
    let (mi_row, mi_col) = (placed.luma_y() / 4, placed.luma_x() / 4);
    let uniform = motion.is_none()
        && block.warp_params == [None, None]
        && !matches!(block.compound_blend, mc::CompoundBlend::Wedge { .. });
    let (step_w, step_h) = if uniform {
        (placed.luma_w().max(8), placed.luma_h().max(8))
    } else {
        (8, 8)
    };
    let hint0 = temporal_ref_order_hint(reference, ref_frame_idx, block.ref_frame0);
    let hint1 = temporal_ref_order_hint(reference, ref_frame_idx, ref_frame1);
    for y in (0..placed.luma_h()).step_by(step_h) {
        for x in (0..placed.luma_w()).step_by(step_w) {
            let mvs = if let Some(motion) = motion {
                motion.temporal_mvs_at_luma_offset(x, y)?
            } else {
                let unit_mv = |params: Option<[i32; 6]>, block_mv: MotionVector| {
                    params.map_or(block_mv, |params| {
                        super::super::find_mv_stack::warp_sub_mv_at(
                            params,
                            mi_row,
                            mi_col,
                            mi_row + y / 4,
                            mi_col + x / 4,
                        )
                    })
                };
                [
                    unit_mv(block.warp_params[0], block.mv),
                    unit_mv(block.warp_params[1], block.mv1),
                ]
            };
            let allowed = wedge_temporal_allowed_lists(
                backend,
                block.compound_blend,
                placed.luma_w(),
                placed.luma_h(),
                x,
                y,
            )?;
            let (order_hints, mvs) = match allowed {
                [true, false] => ([hint0, None], [mvs[0], MotionVector::ZERO]),
                [false, true] => ([hint1, None], [mvs[1], MotionVector::ZERO]),
                _ => ([hint0, hint1], mvs),
            };
            let record = TemporalMotionBlock::new(
                mi_row + y / 4,
                mi_col + x / 4,
                (placed.luma_w() - x).min(step_w).div_ceil(4),
                (placed.luma_h() - y).min(step_h).div_ceil(4),
                mi_rows,
                mi_cols,
                current_order_hint,
                order_hints,
                mvs,
                [None, None],
            );
            match target {
                MotionTarget::Buffered(records) => {
                    TemporalMotionBlock::push_merged(records, x != 0, record);
                }
                MotionTarget::Direct(field) => field.record_block(record),
            }
        }
    }
    Ok(())
}

fn wedge_temporal_allowed_lists(
    backend: splot_core::simd::SimdBackend,
    blend: mc::CompoundBlend,
    luma_width: usize,
    luma_height: usize,
    x: usize,
    y: usize,
) -> Result<[bool; 2]> {
    let mc::CompoundBlend::Wedge { index, sign } = blend else {
        return Ok([true; 2]);
    };
    wedge_dominant_lists(backend, luma_width, luma_height, (index, sign), x, y)
}

#[cold]
#[inline(never)]
fn wedge_dominant_lists(
    backend: splot_core::simd::SimdBackend,
    luma_width: usize,
    luma_height: usize,
    (index, sign): (u8, bool),
    x: usize,
    y: usize,
) -> Result<[bool; 2]> {
    use fearless_simd::{prelude::*, u8x16, u8x32};
    let unit = wedge_mask_unit(luma_width, luma_height, (usize::from(index), sign), (x, y))?;
    let dominant = splot_core::with_simd!(backend, simd => {
        if cfg!(all(target_arch = "x86_64", target_feature = "avx2", target_feature = "popcnt")) {
            let mut counts = [0; 2];
            for lanes in unit.as_chunks::<32>().0 {
                let mask = u8x32::load_array_ref(simd, lanes);
                counts[0] += mask.simd_gt(u8x32::splat(simd, 60)).to_bitmask().count_ones() as u8;
                counts[1] += mask.simd_lt(u8x32::splat(simd, 4)).to_bitmask().count_ones() as u8;
            }
            counts
        } else {
            let (one, zero) = (u8x16::splat(simd, 1), u8x16::splat(simd, 0));
            let (mut first, mut second) = (zero, zero);
            for lanes in unit.as_chunks::<16>().0 {
                let mask = u8x16::load_array_ref(simd, lanes);
                first += mask.saturating_sub(u8x16::splat(simd, 60)).min(one);
                second += u8x16::splat(simd, 4).saturating_sub(mask).min(one);
            }
            [first.reduce_sum(), second.reduce_sum()]
        }
    });
    Ok(if dominant[0] >= 60 {
        [true, false]
    } else if dominant[1] >= 60 {
        [false, true]
    } else {
        [true; 2]
    })
}

pub(super) fn decode_skip_mode_inter_block(
    work_unit: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    sink: &mut super::InterLeafSink<'_>,
    frontier: &DecodeBlockFrontier,
    block_ctx: &mut MvBlockContext,
    neighbour_ctx: &BlockNeighbourContext,
    leaf: (u8, u8, u32),
) -> Result<u32> {
    let super::InterLeafSink {
        sequence,
        core,
        params,
        tile_offset,
        ..
    } = *sink;
    let (ref_frame0, ref_frame1) = skip_mode_reference_pair(
        &params.ref_facts,
        params.num_total_refs,
        neighbour_ctx,
        params.tip_ref_pair,
        tile_offset,
    )?;
    block_ctx.ref_frame0 = ref_frame0;
    block_ctx.ref_frame1 = Some(ref_frame1);
    let ref_mv_idx = read_skip_drl_idx(
        work_unit.cdf_mut().tile_cdfs_mut(),
        symbols,
        params.max_drl_bits_minus_1,
        tile_offset,
    )?;
    let precision = params.mv_config(core)?.precision();
    let blend = mc::CompoundBlend::average_with_implicit_mask(
        CompoundBlendToolConfig::from_sequence(sequence).implicit_mask,
    );
    super::finish_inter_leaf(
        work_unit,
        symbols,
        sink,
        frontier,
        InterBlockSyntax {
            motion: InterMotionSyntax::Compound(CompoundMotionSyntax {
                y_mode: CompoundMode::NearNear,
                ref_frame1,
                skip_mode: true,
                use_optflow: false,
                local_warp: false,
                ref_mv_idx: ref_mv_idx as u8,
                independent_idx: None,
                mvd: [MotionVector::ZERO; 2],
                joint: None,
                jmvd_scale_mode: 0,
                temporal_allowed: true,
                temporal_first: [false; 2],
                use_refinemv: false,
                refinemv_switchable: false,
            }),
            interp: ReconInterpolationFilter::EightTapSharp,
            precision: BlockPrecisionRecord::most_probable(precision),
            skip: leaf.0 == 1,
            use_amvd: false,
            tip_size_16x16: false,
            blend,
        },
        super::deferred_recon::ParsedInterBlock {
            ref_frame0,
            ..Default::default()
        },
        None,
        (block_ctx.bw4, block_ctx.bh4),
        leaf,
    )
}

/// The § 5.20.7.10 `skip_mode_frames` reference pair of a skip-mode block whose neighbours give `neighbour_ctx`; the encoder facade calls it too.
#[expect(clippy::inline_always)]
#[inline(always)]
pub fn skip_mode_reference_pair(
    facts: &FrameRefFacts,
    num_total_refs: usize,
    neighbour_ctx: &BlockNeighbourContext,
    tip_ref_pair: Option<(i8, i8)>,
    tile_offset: ByteOffset,
) -> Result<(i8, i8)> {
    let ref_order_hints = if num_total_refs > 1 {
        Some((facts.hint(0)?, facts.hint(1)?))
    } else {
        None
    };
    let default_pair = skip_mode_default_pair(facts.current, ref_order_hints);
    checked_skip_mode_reference_pair(
        neighbour_ctx.skip_mode_ref_pair(default_pair, tip_ref_pair),
        num_total_refs,
        tile_offset,
    )
}

fn skip_mode_default_pair(
    current: CompoundOrderHint,
    order_hints: Option<(CompoundOrderHint, CompoundOrderHint)>,
) -> (i8, i8) {
    let Some((order_hint0, order_hint1)) = order_hints else {
        return (0, 0);
    };
    let distance = |reference: CompoundOrderHint| {
        if reference.is_restricted() {
            0
        } else {
            current.relative_dist(reference).abs()
        }
    };
    let second = i8::from((distance(order_hint0) - distance(order_hint1)).abs() <= 1);
    (0, second)
}

fn checked_skip_mode_reference_pair(
    pair: (i8, i8),
    num_total_refs: usize,
    tile_offset: ByteOffset,
) -> Result<(i8, i8)> {
    for reference in [pair.0, pair.1] {
        if reference < 0 || reference as usize >= num_total_refs {
            return Err(crate::pipeline::malformed_tile_payload(
                tile_offset,
                SPEC_MODE_INFO,
                DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                    index: reference,
                    list_len: num_total_refs,
                },
            ));
        }
    }
    Ok(pair)
}

pub fn compound_switchable_opfl_reachable(
    opfl_refine_type: u32,
    facts: &FrameRefFacts,
    compound: super::super::compound::CompoundBlockSyntax,
    n4w: usize,
    n4h: usize,
) -> Result<bool> {
    if compound.y_mode == CompoundMode::GlobalGlobal {
        return Ok(false);
    }
    if opfl_refine_type != REFINE_SWITCHABLE || !compound_opfl_block_size_allowed(n4w, n4h) {
        return Ok(false);
    }
    compound_opfl_reference_allowed(facts, compound)
}

fn read_compound_use_optflow_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    y_mode: CompoundMode,
) -> bool {
    let rows = cdfs.block_rows_mut().use_optflow();
    read_row(symbols, row_at(rows, use_optflow_ctx(y_mode))) != 0
}

/// The § 8.3.2 `use_refinemv` context `1 + (YMode - NEAR_NEARMV) + 6 * use_optflow`, reduced by one for optical-flow modes past `GLOBAL_GLOBALMV`.
pub const fn use_refinemv_ctx(y_mode: CompoundMode, use_optflow: bool) -> usize {
    let mode_delta = match y_mode {
        CompoundMode::NearNear => 0usize,
        CompoundMode::NearNew => 1,
        CompoundMode::NewNear => 2,
        CompoundMode::GlobalGlobal => 3,
        CompoundMode::NewNew => 4,
        CompoundMode::JointNew => 5,
    };
    let ctx = 1 + mode_delta + 6 * use_optflow as usize;
    if use_optflow && mode_delta > 3 {
        ctx - 1
    } else {
        ctx
    }
}

/// The § 5.20.7.6 `use_optflow` context: `0` for `NEAR_NEARMV`.
pub fn use_optflow_ctx(y_mode: CompoundMode) -> usize {
    usize::from(y_mode != CompoundMode::NearNear)
}

fn read_compound_use_refinemv_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    y_mode: CompoundMode,
    use_optflow: bool,
) -> bool {
    let rows = cdfs.block_rows_mut().use_refinemv();
    read_row(symbols, row_at(rows, use_refinemv_ctx(y_mode, use_optflow))) != 0
}

const fn compound_reads_second_drl(compound: super::super::compound::CompoundBlockSyntax) -> bool {
    !compound.use_optflow && compound.y_mode.has_second_drl()
}

pub(super) fn select_near_near_candidates(
    independent_indices: Option<[usize; 2]>,
    paired_idx: usize,
    paired: impl FnOnce(usize) -> [MotionVector; 2],
    independent: impl FnOnce([usize; 2]) -> [MotionVector; 2],
) -> [MotionVector; 2] {
    match independent_indices {
        Some(indices) => independent(indices),
        None => paired(paired_idx),
    }
}

pub fn compound_all_opfl_reachable(
    opfl_refine_type: u32,
    facts: &FrameRefFacts,
    compound: super::super::compound::CompoundBlockSyntax,
    n4w: usize,
    n4h: usize,
    blend: mc::CompoundBlend,
) -> Result<bool> {
    if opfl_refine_type != REFINE_ALL || !compound_all_opfl_block_allowed(compound, n4w, n4h, blend)
    {
        return Ok(false);
    }
    compound_opfl_reference_allowed(facts, compound)
}

fn compound_all_opfl_block_allowed(
    compound: super::super::compound::CompoundBlockSyntax,
    n4w: usize,
    n4h: usize,
    blend: mc::CompoundBlend,
) -> bool {
    compound_opfl_block_size_allowed(n4w, n4h)
        && compound.y_mode != CompoundMode::GlobalGlobal
        && matches!(blend, mc::CompoundBlend::Average { .. })
        && blend.cwp_weight() == mc::CWP_EQUAL
}

const fn compound_opfl_block_size_allowed(n4w: usize, n4h: usize) -> bool {
    n4w >= 2 && n4h >= 2
}

fn compound_opfl_reference_allowed(
    facts: &FrameRefFacts,
    compound: super::super::compound::CompoundBlockSyntax,
) -> Result<bool> {
    let Some((ref0, ref1)) = facts.sized_pair(compound.ref_frame0, compound.ref_frame1)? else {
        return Ok(false);
    };
    let d0 = facts.current.relative_dist(ref0);
    let d1 = facts.current.relative_dist(ref1);
    Ok((d0 <= 0) ^ (d1 <= 0))
}

pub fn compound_refinemv_reachable(
    enable_refinemv: bool,
    opfl_refine_type: u32,
    facts: &FrameRefFacts,
    compound: super::super::compound::CompoundBlockSyntax,
    n4w: usize,
    n4h: usize,
) -> Result<bool> {
    if !enable_refinemv || !compound_refinemv_size_allowed(n4w, n4h) {
        return Ok(false);
    }
    if !compound_refinemv_mode_allowed(compound, opfl_refine_type) {
        return Ok(false);
    }
    compound_refinemv_reference_allowed(facts, compound)
}

const fn compound_refinemv_size_allowed(n4w: usize, n4h: usize) -> bool {
    n4w >= 2 && n4h >= 2 && (n4w >= 4 || n4h >= 4)
}

const fn compound_refinemv_mode_allowed(
    compound: super::super::compound::CompoundBlockSyntax,
    opfl_refine_type: u32,
) -> bool {
    !(matches!(compound.y_mode, CompoundMode::GlobalGlobal)
        || opfl_refine_type == REFINE_SWITCHABLE
            && compound.y_mode.has_newmv()
            && !compound.use_optflow)
}

pub fn compound_refinemv_is_switchable(
    compound: super::super::compound::CompoundBlockSyntax,
    opfl_refine_type: u32,
) -> bool {
    compound.y_mode != CompoundMode::NearNear
        && !(compound.y_mode == CompoundMode::JointNew
            && compound.use_optflow
            && opfl_refine_type == REFINE_SWITCHABLE)
}

pub const fn compound_refinemv_active_after_blend(
    refinemv_default: bool,
    blend: mc::CompoundBlend,
) -> bool {
    refinemv_default && matches!(blend, mc::CompoundBlend::Average { .. })
}

fn compound_refinemv_reference_allowed(
    facts: &FrameRefFacts,
    compound: super::super::compound::CompoundBlockSyntax,
) -> Result<bool> {
    let Some((ref0, ref1)) = facts.sized_pair(compound.ref_frame0, compound.ref_frame1)? else {
        return Ok(false);
    };
    let d0 = facts.current.relative_dist(ref0);
    let d1 = facts.current.relative_dist(ref1);
    Ok(d0 != 0 && d0 == -d1)
}

pub fn compound_group_idx_context(
    neighbour_ctx: &BlockNeighbourContext,
    facts: &FrameRefFacts,
    ref_frame0: i8,
    ref_frame1: i8,
) -> Result<usize> {
    let equal_ref_distance = facts.fact(ref_frame0).abs_dist == facts.fact(ref_frame1).abs_dist;
    let furthest_future_ref = facts.furthest_future_ref()?;
    Ok(neighbour_ctx.compound_group_idx_ctx(equal_ref_distance, furthest_future_ref))
}

#[inline]
pub fn compound_joint_mv_projection(
    facts: &FrameRefFacts,
    ref_frame0: i8,
    ref_frame1: i8,
) -> Result<CompoundJointMvProjection> {
    Ok(compound_joint_mv_projection_from_order_hints(
        facts.current,
        facts.hint(ref_frame0)?,
        facts.hint(ref_frame1)?,
    ))
}

#[inline]
fn compound_joint_mv_projection_from_order_hints(
    current: CompoundOrderHint,
    ref0_order_hint: CompoundOrderHint,
    ref1_order_hint: CompoundOrderHint,
) -> CompoundJointMvProjection {
    let rel0 = ref0_order_hint.relative_dist(current);
    let rel1 = ref1_order_hint.relative_dist(current);
    let mut first_dist = rel0.abs();
    let mut second_dist = rel1.abs();
    let base_list = usize::from(
        first_dist < second_dist
            || (!ref0_order_hint.is_restricted() && ref1_order_hint.is_restricted()),
    );
    if base_list == 1 {
        core::mem::swap(&mut first_dist, &mut second_dist);
    }
    let same_side = compound_references_same_side(current, ref0_order_hint, ref1_order_hint);
    if !same_side {
        second_dist = -second_dist;
    }
    CompoundJointMvProjection {
        base_list: base_list as u8,
        first_dist,
        second_dist,
    }
}

pub(super) fn project_joint_mvd(diff: MotionVector, num: i32, den: i32) -> MotionVector {
    let num = num.clamp(-31, 31);
    let den = den.clamp(1, 31);
    let frac = i64::from(num) * i64::from(MV_PROJECTION_DIV_MULT[den as usize]);
    MotionVector {
        row: project_joint_mvd_component(diff.row, frac),
        col: project_joint_mvd_component(diff.col, frac),
    }
}

fn project_joint_mvd_component(component: i32, frac: i64) -> i32 {
    let product = i64::from(component) * frac;
    let rounded = (product + 8192 + (product >> 63)) >> 14;
    rounded.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

pub(super) fn scale_joint_projected_mvd(
    mut projected: MotionVector,
    jmvd_scale_mode: u8,
    use_amvd: bool,
) -> MotionVector {
    if use_amvd {
        match jmvd_scale_mode {
            1 => {
                projected.row = projected.row.saturating_mul(2);
                projected.col = projected.col.saturating_mul(2);
            }
            2 => {
                projected.row /= 2;
                projected.col /= 2;
            }
            _ => {}
        }
        return projected;
    }
    match jmvd_scale_mode {
        1 => projected.row = projected.row.saturating_mul(2),
        2 => projected.col = projected.col.saturating_mul(2),
        3 => projected.row /= 2,
        4 => projected.col /= 2,
        _ => {}
    }
    projected
}

pub(super) fn add_mv_clamped(pred: MotionVector, diff: MotionVector) -> MotionVector {
    MotionVector {
        row: mv_clamp_to_integer(pred.row.saturating_add(diff.row)),
        col: mv_clamp_to_integer(pred.col.saturating_add(diff.col)),
    }
}

fn read_compound_use_amvd_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    enable_adaptive_mvd: bool,
    y_mode: CompoundMode,
    use_optflow: bool,
    ctx: usize,
    tile_offset: ByteOffset,
) -> Result<bool> {
    let Some(selector) = compound_use_amvd_selector(enable_adaptive_mvd, y_mode, use_optflow, ctx)
    else {
        return Ok(false);
    };
    let use_amvd = cdfs
        .read_block_symbol(selector, symbols)
        .map_err(|error| symbol_read_error(error, tile_offset))?;
    Ok(use_amvd != 0)
}

/// The `use_amvd` selector of a compound block coding `y_mode` (§ 5.20.7.6); `None` where the decoder reads no `use_amvd`.
pub fn compound_use_amvd_selector(
    enable_adaptive_mvd: bool,
    y_mode: CompoundMode,
    use_optflow: bool,
    ctx: usize,
) -> Option<TileCdfSelector> {
    y_mode
        .use_amvd_index(use_optflow)
        .filter(|_| enable_adaptive_mvd)
        .map(|index| TileCdfSelector::UseAmvd { index, ctx })
}

fn read_compound_jmvd_scale_mode_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    y_mode: CompoundMode,
    use_amvd: bool,
) -> u8 {
    if y_mode != CompoundMode::JointNew {
        return 0;
    }
    let rows = cdfs.block_rows_mut();
    let scale_mode = if use_amvd {
        read_row(symbols, rows.jmvd_adaptive_scale_mode())
    } else {
        read_row(symbols, rows.jmvd_scale_mode())
    };
    scale_mode as u8
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompoundBlendInput {
    pub use_optflow: bool,
    pub joint_amvd: bool,
    pub switchable_refinemv_on: bool,
    pub n4w: usize,
    pub n4h: usize,
    pub block_size_index: usize,
    pub comp_group_idx_ctx: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompoundBlendToolConfig {
    pub(super) masked_enabled: bool,
    pub(super) implicit_mask: bool,
}

impl CompoundBlendToolConfig {
    pub fn from_sequence(sequence: &SequenceHeader) -> Self {
        Self {
            masked_enabled: sequence
                .inter
                .as_ref()
                .is_some_and(|inter| inter.enable_masked_compound),
            implicit_mask: sequence
                .inter
                .as_ref()
                .is_some_and(|inter| inter.enable_imp_msk_bld),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompoundCwpInput {
    pub y_mode: CompoundMode,
    pub jmvd_scale_mode: u8,
    pub use_optflow: bool,
    pub use_refinemv: bool,
    pub motion_simple: bool,
    pub ref_frame0: i8,
    pub ref_frame1: i8,
    pub blend: mc::CompoundBlend,
}

#[derive(Clone, Copy)]
struct CompoundCwpContext<'a> {
    sequence: &'a SequenceHeader,
    facts: &'a FrameRefFacts,
}

fn read_compound_blend_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    tools: CompoundBlendToolConfig,
    input: CompoundBlendInput,
    tile_offset: ByteOffset,
) -> Result<mc::CompoundBlend> {
    let average_blend = mc::CompoundBlend::average_with_implicit_mask(tools.implicit_mask);
    if !compound_reads_group_idx(tools, input) {
        return Ok(average_blend);
    }
    let rows = cdfs.block_rows_mut().comp_group_idx();
    if read_row(symbols, row_at(rows, input.comp_group_idx_ctx)) == 0 {
        return Ok(average_blend);
    }
    let compound_type = if wedge_bits(input.block_size_index) == 0 {
        MaskedCompoundType::DiffWeighted
    } else {
        match read_row(symbols, cdfs.block_rows_mut().compound_type()) {
            0 => MaskedCompoundType::Wedge,
            _ => MaskedCompoundType::DiffWeighted,
        }
    };
    match compound_type {
        MaskedCompoundType::DiffWeighted => {
            let mask_type = symbols.read_literal(1).map_err(|error| {
                symbol_read_error(BlockSymbolTraceReadError::Symbol(error), tile_offset)
            })? != 0;
            Ok(mc::CompoundBlend::DiffWeighted { inverse: mask_type })
        }
        MaskedCompoundType::Wedge => {
            let index = read_wedge_mode_syntax(cdfs, symbols, tile_offset)?;
            let sign = symbols.read_bool().map_err(|error| {
                symbol_read_error(BlockSymbolTraceReadError::Symbol(error), tile_offset)
            })?;
            Ok(mc::CompoundBlend::Wedge { index, sign })
        }
    }
}

/// Whether `read_compound_type` (§ 5.20.7.16) reads `comp_group_idx`.
pub const fn compound_reads_group_idx(
    tools: CompoundBlendToolConfig,
    input: CompoundBlendInput,
) -> bool {
    !(input.use_optflow
        || input.joint_amvd
        || input.switchable_refinemv_on
        || !tools.masked_enabled
        || compound_blend_is_thin(input.n4w, input.n4h))
}

const fn compound_blend_is_thin(n4w: usize, n4h: usize) -> bool {
    (n4w == 1 && n4h >= 4) || (n4h == 1 && n4w >= 4)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MaskedCompoundType {
    Wedge,
    DiffWeighted,
}

pub fn wedge_bits(block_size_index: usize) -> u8 {
    const WEDGE_BITS: [u8; 29] = [
        0, 0, 0, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 0, 0, 4, 4,
    ];
    WEDGE_BITS.get(block_size_index).copied().unwrap_or(0)
}

pub const CWP_WEIGHTING_FACTOR: [[i16; 5]; 2] = [[8, 12, 4, 10, 6], [8, 12, 4, 20, -4]];

fn read_compound_cwp_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    context: CompoundCwpContext<'_>,
    input: CompoundCwpInput,
) -> Result<mc::CompoundBlend> {
    let cwp_enabled = context
        .sequence
        .inter
        .as_ref()
        .is_some_and(|inter| inter.enable_cwp);
    if !compound_cwp_signal_allowed(cwp_enabled, input) {
        return Ok(input.blend);
    }
    let mut coding_idx = 0usize;
    for idx in 0..CWP_WEIGHTING_FACTOR[0].len() - 1 {
        let symbol = read_row(symbols, row_at(cdfs.block_rows_mut().cwp_idx(), idx));
        coding_idx = idx + usize::from(symbol != 0);
        if symbol == 0 {
            break;
        }
    }
    let same_side = compound_cwp_same_side(context.facts, input.ref_frame0, input.ref_frame1)?;
    Ok(input
        .blend
        .average_with_cwp_weight(CWP_WEIGHTING_FACTOR[usize::from(same_side)][coding_idx]))
}

pub fn compound_cwp_signal_allowed(cwp_enabled: bool, input: CompoundCwpInput) -> bool {
    cwp_enabled
        && !input.use_optflow
        && !input.use_refinemv
        && input.motion_simple
        && compound_cwp_mode_allowed(input.y_mode, input.jmvd_scale_mode)
        && matches!(input.blend, mc::CompoundBlend::Average { .. })
}

const fn compound_cwp_mode_allowed(y_mode: CompoundMode, jmvd_scale_mode: u8) -> bool {
    matches!(y_mode, CompoundMode::NearNear)
        || matches!(y_mode, CompoundMode::JointNew) && jmvd_scale_mode == 0
}

pub fn compound_cwp_same_side(
    facts: &FrameRefFacts,
    ref_frame0: i8,
    ref_frame1: i8,
) -> Result<bool> {
    Ok(compound_references_same_side(
        facts.current,
        facts.hint(ref_frame0)?,
        facts.hint(ref_frame1)?,
    ))
}

fn compound_references_same_side(
    current: CompoundOrderHint,
    ref0_order_hint: CompoundOrderHint,
    ref1_order_hint: CompoundOrderHint,
) -> bool {
    let d0 = ref0_order_hint.frame_distance_from(current);
    let d1 = ref1_order_hint.frame_distance_from(current);
    (d0 < 0 && d1 < 0) || (d0 > 0 && d1 > 0)
}

#[cfg(test)]
mod tests;

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_wedge() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    use std::hint::black_box;

    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let id = format!("wedge.dominance.mask-scan.{}", backend.kind());
    let mut seen = [false; 3];
    for index in 0..68u8 {
        for (x, y) in [(0, 0), (8, 0), (0, 8), (8, 8)] {
            let rows = splot_recon::wedge_mask_rows(16, 16, usize::from(index), false).unwrap();
            let mask: Vec<_> = rows
                .skip(y)
                .take(8)
                .flat_map(|row| row[x..x + 8].iter().copied())
                .collect();
            let first = mask.iter().filter(|&&m| m > 60).count();
            let second = mask.iter().filter(|&&m| m < 4).count();
            let (class, suffix, expected) = if first >= 60 {
                (0, "/first", [true, false])
            } else if second >= 60 {
                (1, "/second", [false, true])
            } else {
                (2, "/mixed", [true, true])
            };
            let original = index == 2 && (x, y) == (0, 0);
            let suffix = if original {
                ""
            } else if !seen[class] {
                seen[class] = true;
                suffix
            } else {
                continue;
            };
            let label = format!("compound/wedge-dominant/8x8{suffix}");
            let descriptor = format!(
                r#"{{"version":1,"operation":"wedge.dominance","block":[16,16],"unit":[8,8],"origin":[{x},{y}],"index":{index},"sign":false,"samples_per_call":64,"parity":true}}"#
            );
            let fixture = Fixture {
                workload_id: &label,
                descriptor: &descriptor,
                input_fingerprint: fingerprint(mask),
                implementation: &id,
                source: KernelSource::Composite,
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                production_dispatch: true,
            };
            checked_case(
                &label,
                &fixture,
                &mut (),
                |()| {
                    wedge_dominant_lists(backend, 16, 16, black_box((index, false)), x, y).unwrap()
                },
                |(), got| assert_eq!(got, expected, "{label}"),
            );
        }
        if index >= 2 && seen.iter().all(|&x| x) {
            break;
        }
    }
    assert_eq!(seen, [true; 3]);
}
