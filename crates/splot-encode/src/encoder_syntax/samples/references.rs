// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The decoder's inter prediction into the reconstruction of a tile, from its
//! reference frames or, for intra block copy, from the reconstruction.

use std::cell::OnceCell;

use splot_core::span::ByteOffset;
use splot_decode::codec_shared::CodecSample;
use splot_decode::codec_shared::prediction::inter::block::compound_path::FrameRefFacts;
use splot_decode::codec_shared::prediction::inter::block::intrabc::IntrabcReconCommand;
use splot_decode::codec_shared::prediction::inter::block::tip;
use splot_decode::codec_shared::prediction::inter::find_mv_stack::{
    TemporalMotionBlock, TemporalMvContext,
};
use splot_decode::codec_shared::prediction::inter::reference::ReferencePlanes;
use splot_decode::codec_shared::prediction::inter::{
    InterReferenceState, InterResidual, InterResidualBlock, MotionVector, PlacedInterBlock,
    ReferenceMetadata, RowReferences, hold_reference_slot, hold_row_references, mc,
};
use splot_decode::codec_shared::tile_payload::TileBlockDecodedState;
use splot_decode::error::{DecodeHeaderStateError, Result};
use splot_recon::{
    CurrentFrameSurface, DecodedFrameInfo, InterpolationFilter, PlaneId, PlaneSlice, ReconSample,
    SubpelPredictParams, subpel_predict_block_strided_into_with,
};

use super::{LumaRect, TileSamples, front, rule};
use crate::encoder_syntax::IntraTileSyntax;
use crate::frame::{ByDepth, by_depth};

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
}

impl<T: CodecSample> TileSamples<T> {
    /// Predicts `placed` with its interintra blend or its BAWP, which also
    /// read the reconstruction around it: `edges` has the decoded blocks and
    /// `enable_ibp`.
    pub(in crate::encoder_syntax) fn predict_inter_blend(
        &mut self,
        placed: &PlacedInterBlock,
        lists: Lists<'_>,
        edges: (&TileBlockDecodedState, bool),
    ) -> Result<()> {
        let pair = (placed.block.ref_frame0, placed.block.ref_frame1);
        T::predict_inter_block_with_neighbours(
            self.backend,
            &mut self.workspace,
            &mut self.interintra,
            placed,
            edges,
            (lists.0, &held(&self.references, lists, pair)),
            &self.references,
        )
    }

    /// Predicts `placed` by motion compensation alone.
    pub(in crate::encoder_syntax) fn predict_inter(
        &mut self,
        placed: &PlacedInterBlock,
        lists: Lists<'_>,
    ) -> Result<()> {
        let pair = (placed.block.ref_frame0, placed.block.ref_frame1);
        T::predict_inter_block(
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
        T::predict_refined_inter_block(
            self.backend,
            &mut CurrentFrameSurface::Frame(&mut self.workspace),
            units,
            placed,
            refinemv,
            (lists.0, &held(&self.references, lists, pair)),
            &self.references,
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
        T::predict_tip_block(
            self.backend,
            &mut CurrentFrameSurface::Frame(&mut self.workspace),
            scratch,
            records,
            placed,
            plan,
            temporal,
            references,
            predict,
        )
    }

    /// Predicts the intra block copy of `command` (§ 7.11.4).
    pub(in crate::encoder_syntax) fn predict_copy(
        &mut self,
        command: &IntrabcReconCommand,
    ) -> Result<()> {
        T::predict_intrabc_block(self.backend, &mut self.workspace, command)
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
        T::add_inter_residual(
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

/// The luma of the reference frames that the lists of a frame name.
pub(crate) struct ReferenceLuma<'a, T: ReconSample> {
    samples: &'a TileSamples<T>,
    lists: Lists<'a>,
    /// The first list that this read, which the search of fractional vectors reads again.
    first: OnceCell<(usize, ReferencePlanes<'a, T>)>,
}

impl IntraTileSyntax {
    /// The luma of the reference frames in the sample type of the video.
    ///
    /// # Errors
    /// Returns an error in an intra frame.
    #[inline]
    pub(crate) fn reference_luma(
        &self,
    ) -> super::Result<ByDepth<ReferenceLuma<'_, u8>, ReferenceLuma<'_, u16>>> {
        let lists = self.inter_ref()?.tile.lists();
        Ok(by_depth!(map &self.samples, samples => ReferenceLuma::new(samples, lists)))
    }
}

impl<'a, T: ReconSample> ReferenceLuma<'a, T> {
    pub(super) fn new(samples: &'a TileSamples<T>, lists: Lists<'a>) -> Self {
        Self {
            samples,
            lists,
            first: OnceCell::new(),
        }
    }

    /// Writes the decoder's row-major luma prediction of `rect` from list
    /// reference `ref_frame` with `motion` to the front of `predicted`, which
    /// only grows, and returns its length.
    ///
    /// # Errors
    /// Returns an error for a missing reference.
    pub(crate) fn predict_into(
        &self,
        ref_frame: usize,
        rect: LumaRect,
        motion: (MotionVector, InterpolationFilter),
        predicted: &mut Vec<T>,
    ) -> super::Result<usize> {
        let (width, n) = (rect.2, rect.2 * rect.3);
        let (out, backend) = (front(predicted, n), self.samples.backend);
        self.with_subpel(ref_frame, rect, motion, |view, params| {
            subpel_predict_block_strided_into_with(backend, view, params, out, width)
        })
        .and_then(|predicted| Ok(predicted?))
        .map_err(rule("luma prediction"))?;
        Ok(n)
    }

    /// [`Self::predict_into`] from an unscaled `reference` with `pad` copies of its edge samples on
    /// each side, which are what the decoder reads there.
    pub(crate) fn predict_padded(
        &self,
        (reference, pad): (PlaneSlice<'_, T>, usize),
        (x, y, w, h): LumaRect,
        (mv, interp): (MotionVector, InterpolationFilter),
        predicted: &mut Vec<T>,
    ) -> super::Result<usize> {
        const STEP: i32 = 1 << 10;
        let start = |at: usize, mv: i32| (at + pad) as i32 * STEP + mv * (STEP / 8) + 32;
        let params = SubpelPredictParams {
            interp,
            w,
            h,
            start_x: start(x, mv.col),
            start_y: start(y, mv.row),
            step_x: STEP,
            step_y: STEP,
            first_x: 0,
            first_y: 0,
            last_x: reference.width() as i32 - 1,
            last_y: reference.height() as i32 - 1,
            bit_depth: self.samples.info().bit_depth(),
        };
        let (out, backend) = (front(predicted, w * h), self.samples.backend);
        subpel_predict_block_strided_into_with(backend, &reference, &params, out, w)
            .map_err(rule("luma prediction"))?;
        Ok(w * h)
    }

    /// Calls `read` with the luma of list reference `ref_frame` and the
    /// § 7.11.3.3 parameters of the zero vector at the origin, whose steps
    /// tell the scale of a reference of another size.
    ///
    /// # Errors
    /// Returns an error for a missing reference.
    pub(crate) fn read<R>(
        &self,
        ref_frame: usize,
        read: impl FnOnce(&PlaneSlice<'_, T>, &SubpelPredictParams) -> R,
    ) -> super::Result<R> {
        let motion = (MotionVector::ZERO, InterpolationFilter::EightTap);
        self.with_subpel(ref_frame, (0, 0, 8, 8), motion, read)
            .map_err(rule("reference luma"))
    }

    /// Calls `read` with the plane view and the § 7.11.3.3 parameters that
    /// predict the luma `rect` from list reference `ref_frame` with
    /// `(mv, filter)`.
    fn with_subpel<R>(
        &self,
        ref_frame: usize,
        (x, y, w, h): LumaRect,
        (mv, filter): (MotionVector, InterpolationFilter),
        read: impl FnOnce(&PlaneSlice<'_, T>, &SubpelPredictParams) -> R,
    ) -> Result<R> {
        let other;
        let planes = match self.first.get() {
            Some((list, planes)) if *list == ref_frame => planes,
            Some(_) => {
                other = self.planes(ref_frame)?;
                &other
            }
            None => {
                let planes = self.planes(ref_frame)?;
                &self.first.get_or_init(|| (ref_frame, planes)).1
            }
        };
        let (view, _, params) = mc::plane_prediction(
            self.samples.info(),
            planes,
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

    /// The planes of list reference `ref_frame`.
    fn planes(&self, ref_frame: usize) -> Result<ReferencePlanes<'a, T>> {
        let (ref_frame_idx, facts) = self.lists;
        let scalings = i8::try_from(ref_frame)
            .ok()
            .and_then(|list| facts.scalings(list));
        let (Some(&slot), Some(scalings)) = (ref_frame_idx.get(ref_frame), scalings) else {
            return Err(DecodeHeaderStateError::InvalidInterReferenceMap.into());
        };
        Ok(hold_reference_slot(&self.samples.references, slot)?.samples(scalings))
    }
}
