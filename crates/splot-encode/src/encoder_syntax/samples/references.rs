// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The decoder's inter prediction into the reconstruction of a tile, from its
//! reference frames or, for intra block copy, from the reconstruction.

use splot_core::span::ByteOffset;
use splot_decode::codec_shared::prediction::inter::block::compound_path::FrameRefFacts;
use splot_decode::codec_shared::prediction::inter::block::intrabc::IntrabcReconCommand;
use splot_decode::codec_shared::prediction::inter::block::{prediction, tip};
use splot_decode::codec_shared::prediction::inter::find_mv_stack::{
    TemporalMotionBlock, TemporalMvContext,
};
use splot_decode::codec_shared::prediction::inter::{
    InterReferenceState, InterResidual, InterResidualBlock, MotionVector, PlacedInterBlock,
    ReferenceMetadata, RowReferences, add_inter_residual_u16, hold_reference_slot,
    hold_row_references, mc,
};
use splot_decode::codec_shared::tile_payload::TileBlockDecodedState;
use splot_decode::error::{DecodeHeaderStateError, Result};
use splot_recon::{
    CurrentFrameSurface, DecodedFrameInfo, InterpolationFilter, PlaneId, PlaneSlice, ReconSample,
    SubpelPredictParams, subpel_predict_block_strided_into_with,
};

use super::{CodedSample, LumaRect, TileSamples, rule};
use crate::encoder_syntax::IntraTileSyntax;

/// `ref_frame_idx` of a frame and the facts of the references it lists.
pub(in crate::encoder_syntax) type Lists<'a> = (&'a [u32], &'a FrameRefFacts);

/// The planes of the one or two list references that a block predicts from.
fn held<'a, T: ReconSample>(
    references: &'a InterReferenceState<T>,
    lists: Lists<'a>,
    (first, second): (i8, Option<i8>),
) -> RowReferences<'a, T> {
    hold_row_references(references, lists, |list| {
        list == first || Some(list) == second
    })
}

impl<T: ReconSample> TileSamples<T> {
    /// What the tile reads of its reference frames apart from their samples.
    pub(in crate::encoder_syntax) fn reference_metadata(&self) -> &ReferenceMetadata {
        &self.references
    }

    /// The geometry of the reconstruction.
    pub(in crate::encoder_syntax) fn info(&self) -> DecodedFrameInfo {
        self.workspace.info()
    }

    /// Predicts `placed` with its interintra blend or its BAWP, which also
    /// read the reconstruction around it.
    pub(in crate::encoder_syntax) fn predict_inter_blend(
        &mut self,
        placed: &PlacedInterBlock,
        lists: Lists<'_>,
        (block_decoded, enable_ibp): (&TileBlockDecodedState, bool),
    ) -> Result<()> {
        let pair = (placed.block.ref_frame0, placed.block.ref_frame1);
        let bit_depth = self.info().bit_depth();
        prediction::reconstruct_placed_inter_block(
            self.backend,
            &mut self.interintra,
            &mut self.workspace,
            placed,
            block_decoded,
            (lists.0, &held(&self.references, lists, pair)),
            &self.references,
            bit_depth,
            enable_ibp,
            ByteOffset::new(0),
        )
    }

    /// Calls `read` with the plane view and the § 7.11.3.3 parameters that
    /// predict the luma `rect` from list reference `ref_frame` with
    /// `(mv, filter)`.
    fn with_luma_subpel<R>(
        &self,
        (ref_frame_idx, facts): Lists<'_>,
        ref_frame: usize,
        (x, y, w, h): LumaRect,
        (mv, filter): (MotionVector, InterpolationFilter),
        read: impl FnOnce(&PlaneSlice<'_, T>, &SubpelPredictParams) -> R,
    ) -> Result<R> {
        let scalings = i8::try_from(ref_frame)
            .ok()
            .and_then(|list| facts.scalings(list));
        let (Some(&slot), Some(scalings)) = (ref_frame_idx.get(ref_frame), scalings) else {
            return Err(DecodeHeaderStateError::InvalidInterReferenceMap.into());
        };
        let planes = hold_reference_slot(&self.references, slot)?.samples(scalings);
        let (view, _, params) = mc::plane_prediction(
            self.info(),
            &planes,
            PlaneId::Y,
            mc::McBlockRect::from_luma_rect(x, y, w, h),
            mv,
            filter,
            0,
            0,
            ByteOffset::new(0),
        )?;
        Ok(read(view, &params))
    }

    /// [`IntraTileSyntax::predict_luma_into`] from the references of `lists`.
    pub(super) fn predict_luma_into(
        &self,
        lists: Lists<'_>,
        ref_frame: usize,
        rect: LumaRect,
        motion: (MotionVector, InterpolationFilter),
        predicted: &mut Vec<T>,
    ) -> Result<usize> {
        let (width, n) = (rect.2, rect.2 * rect.3);
        if predicted.len() < n {
            predicted.resize(n, T::default());
        }
        let out = &mut predicted[..n];
        self.with_luma_subpel(lists, ref_frame, rect, motion, |view, params| {
            subpel_predict_block_strided_into_with(self.backend, view, params, out, width)
        })??;
        Ok(n)
    }
}

/// The decoder has these entry points for one sample type only.
impl TileSamples<CodedSample> {
    /// Predicts `placed` by motion compensation alone.
    pub(in crate::encoder_syntax) fn predict_inter(
        &mut self,
        placed: &PlacedInterBlock,
        lists: Lists<'_>,
    ) -> Result<()> {
        let pair = (placed.block.ref_frame0, placed.block.ref_frame1);
        prediction::reconstruct_pure_inter_block_u16(
            self.backend,
            &mut CurrentFrameSurface::Frame(&mut self.workspace),
            placed,
            (lists.0, &held(&self.references, lists, pair)),
            &self.references,
        )
    }

    /// The decoder's refined motion of the compound block `placed` with
    /// `(use_refinemv, refinemv_switchable)` into `units`; with `predict`,
    /// also its prediction.
    pub(in crate::encoder_syntax) fn predict_refined(
        &mut self,
        placed: &PlacedInterBlock,
        lists: Lists<'_>,
        refinemv: (bool, bool),
        units: &mut mc::RefinedUnits,
        predict: bool,
    ) -> Result<()> {
        let pair = (placed.block.ref_frame0, placed.block.ref_frame1);
        prediction::predict_refined_inter_block_u16(
            self.backend,
            &mut CurrentFrameSurface::Frame(&mut self.workspace),
            units,
            placed,
            refinemv,
            (
                (lists.0, &held(&self.references, lists, pair)),
                &self.references,
            ),
            predict,
        )
    }

    /// The decoder's § 7.11.3 TIP motion of `placed` under `plan`, whose unit
    /// records it appends to `records`; with `predict`, also its prediction.
    pub(in crate::encoder_syntax) fn predict_tip(
        &mut self,
        placed: &PlacedInterBlock,
        lists: Lists<'_>,
        (plan, temporal, pair): (&tip::TipFramePlan, &TemporalMvContext, (i8, i8)),
        (scratch, records): (
            &mut tip::TipReconstructScratch,
            &mut Vec<TemporalMotionBlock>,
        ),
        predict: bool,
    ) -> Result<()> {
        let held = held(&self.references, lists, (pair.0, Some(pair.1)));
        let references = plan.row_references((lists.0, &held), &self.references)?;
        tip::predict_block_u16(
            self.backend,
            scratch,
            &mut CurrentFrameSurface::Frame(&mut self.workspace),
            records,
            predict,
            placed,
            plan,
            temporal,
            references,
        )
    }

    /// Predicts the intra block copy of `command` (§ 7.11.4).
    pub(in crate::encoder_syntax) fn predict_copy(
        &mut self,
        command: &IntrabcReconCommand,
    ) -> Result<()> {
        command.predict_u16(self.backend, &mut self.workspace)
    }

    /// Adds the inter residual of `blocks` with their `levels` at `qindex` to
    /// the reconstruction.
    pub(in crate::encoder_syntax) fn add_inter_residual(
        &mut self,
        blocks: &[InterResidualBlock],
        levels: &[i32],
        qindex: u32,
        use_ddt: bool,
    ) -> Result<()> {
        let bit_depth = self.info().bit_depth();
        add_inter_residual_u16(
            self.backend,
            &mut CurrentFrameSurface::Frame(&mut self.workspace),
            &InterResidual::new(0..blocks.len()),
            blocks,
            levels,
            qindex,
            true,
            use_ddt,
            bit_depth,
        )
    }
}

impl IntraTileSyntax {
    /// Writes the decoder's row-major luma prediction of `rect` from list
    /// reference `ref_frame` with `motion` to the front of `predicted`, which
    /// only grows, and returns its length.
    ///
    /// # Errors
    /// Returns an error in an intra frame or for a missing reference.
    pub(crate) fn predict_luma_into(
        &self,
        ref_frame: usize,
        rect: LumaRect,
        motion: (MotionVector, InterpolationFilter),
        predicted: &mut Vec<CodedSample>,
    ) -> super::Result<usize> {
        let lists = self.inter_ref()?.tile.lists();
        self.samples
            .predict_luma_into(lists, ref_frame, rect, motion, predicted)
            .map_err(rule("luma prediction"))
    }

    /// Calls `read` with the luma of list reference `ref_frame` and the
    /// § 7.11.3.3 parameters of the zero vector at the origin, whose steps
    /// tell the scale of a reference of another size.
    ///
    /// # Errors
    /// Returns an error in an intra frame or for a missing reference.
    pub(crate) fn with_reference_luma<R>(
        &self,
        ref_frame: usize,
        read: impl FnOnce(&PlaneSlice<'_, CodedSample>, &SubpelPredictParams) -> R,
    ) -> super::Result<R> {
        let lists = self.inter_ref()?.tile.lists();
        let motion = (MotionVector::ZERO, InterpolationFilter::EightTap);
        self.samples
            .with_luma_subpel(lists, ref_frame, (0, 0, 8, 8), motion, read)
            .map_err(rule("reference luma"))
    }
}
