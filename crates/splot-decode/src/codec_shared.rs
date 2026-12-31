// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Internal AV2 syntax, context, and reconstruction primitives shared between `splot-decode` and `splot-encode`. Not part of the stable public API. The encoder runs the decoder stages on samples through the methods of [`CodecSample`], because a generic function would be compiled again in `splot-encode`.

use std::sync::Arc;

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::simd::SimdBackend;
use splot_core::span::ByteOffset;
use splot_parallel::WorkerPool;
use splot_recon::{
    BitDepth, CurrentFrameSurface, CurrentFrameWorkspace, DecodedFrame, FramePlaneSamples,
    LoopRestorationSource, ReconSample,
};

use crate::Result;
use crate::filters::wienerns_lr::{
    FrameFilterRecords, recon::WienerNsLrReconSink, recon::lr_pipeline_state_error,
};
use crate::filters::{bru, deblock, gdf};
use crate::pipeline::general_intra::ResidualWorkspace;
use crate::prediction::inter::{self, InterReferenceState, block, mc};
use crate::residual::pipeline::{ReconStep, ResidualPlanePlan, chroma_pair};

pub use crate::bitstream::tile_payload;
pub mod filters {
    pub use crate::filters::{bru, ccso, cdef, deblock, gdf, wienerns_lr};
}
pub mod pipeline {
    pub use crate::pipeline::{
        deblock_quant_deltas, derive_visible_luma_rect, frame_engine, frame_ref_update_from_core,
        general_intra, inflight, is_key_or_switch, malformed_tile_payload,
    };
}
pub mod prediction {
    pub use crate::prediction::{chroma, inter, intra_edge};
}
pub mod reference {
    pub use crate::reference::buffer;
}
pub mod residual {
    pub use crate::residual::pipeline;
}
pub mod tile {
    pub use crate::tile::{
        SB_ROW_WINDOW_ABOVE_ROWS, SbRowWindow, block_context, frame_superblock_h4,
    };
}

macro_rules! codec_sample {
    ($(#[$meta:meta])* pub trait CodecSample { $($(#[$doc:meta])* fn $name:ident $([$life:lifetime])? ($($arg:ident: $ty:ty),*) -> $ret:ty => $body:expr;)* }) => {
        $(#[$meta])*
        pub trait CodecSample: ReconSample { $($(#[$doc])* fn $name $(<$life>)? ($($arg: $ty),*) -> $ret;)* }
        impl CodecSample for u8 { $(fn $name $(<$life>)? ($($arg: $ty),*) -> $ret { $body })* }
        impl CodecSample for u16 { $(fn $name $(<$life>)? ($($arg: $ty),*) -> $ret { $body })* }
    };
}
codec_sample! {
    /// A sample type of coded frames, with the decoder stages that the encoder runs on its samples.
    ///
    /// The methods are compiled in this crate for each sample type. [`ReconSample`] seals the trait.
    pub trait CodecSample {
        /// Runs the loop filters of the frame `core` (§ 7.2) on the samples of `sink`, on the threads of `workers` or, without them, on this one.
        fn filter_frame(backend: SimdBackend, sink: WienerNsLrReconSink<Self>, core: Arc<FrameHeaderCore>, disable_loopfilters_across_tiles: bool, deblock_quant_deltas: deblock::DeblockQuantDeltas, workers: Option<&WorkerPool>) -> Result<DecodedFrame<Self>> =>
            sink.into_filtered_frame(backend, core, disable_loopfilters_across_tiles, deblock_quant_deltas, None, workers).and_then(frozen_frame);
        /// Runs one deblocking pass (`pass`: 0 vertical, 1 horizontal) of `plane` over storage dimensions `(width, height)` and writes active-line flags to `live_out`.
        fn deblock_plane_pass(backend: SimdBackend, cache: &deblock::DeblockFactsCache, scratch: &mut deblock::DeblockPassScratch, params: (usize, usize, i32, i32, BitDepth, splot_recon::PixelFormat), plane_buf: (&mut [Self], usize, usize, usize), live_out: &mut Vec<bool>) -> Result<()> =>
            deblock::deblock_plane_pass(backend, cache, scratch, params, plane_buf, live_out);
        /// Runs only the loop restoration of the frame `core` on the post-CDEF/CCSO samples of `sink`, with the § 7.20.2 rows outside a stripe from `deblocked`, on the same threads.
        fn restore_frame(backend: SimdBackend, sink: WienerNsLrReconSink<Self>, core: FrameHeaderCore, disable_loopfilters_across_tiles: bool, deblocked: &DecodedFrame<Self>, workers: Option<&WorkerPool>) -> Result<DecodedFrame<Self>> =>
            sink.into_restored_frame(backend, core, disable_loopfilters_across_tiles, deblocked, workers).and_then(frozen_frame);
        /// Writes the signed GDF errors of enabled luma runs (§ 7.20.5) into the zeroed stripe `output`. `geometry` has the frame width and height, the first row, the height and the stride of the stripe. `cdef` has its samples after CDEF and CCSO with their stride, and `row` gives the source rows outside it.
        fn collect_gdf_errors['a](backend: SimdBackend, core: &FrameHeaderCore, geometry: (usize, usize, usize, usize, usize), cdef: (&'a [Self], usize), output: &mut [i16], grid: Option<&gdf::GdfBlockGrid>, bit_depth: BitDepth, disable_loopfilters_across_tiles: bool, reference: Option<gdf::GdfReferenceContext>, bru_modes: Option<&bru::BruModeMap>, row: &dyn Fn(LoopRestorationSource, usize) -> Option<&'a [Self]>) -> Result<()> =>
            gdf::collect_errors(backend, core, geometry, cdef, output, grid, bit_depth, disable_loopfilters_across_tiles, reference, bru_modes, row);
        /// Predicts the `TIP_FRAME_AS_OUTPUT` frame `core` (§ 7.10.6) from `reference`.
        fn tip_output(backend: SimdBackend, sequence: &SequenceHeader, core: &FrameHeaderCore, reference: &InterReferenceState<Self>, geometry: inter::FrameDecodeGeometry) -> Result<DecodedFrame<Self>> =>
            block::tip::reconstruct_output(backend, &mut inter::InterDecodeScratch::default(), FramePlaneSamples::default(), sequence, core, reference, geometry, ByteOffset::new(0)).map(|(frame, _)| frame);
        /// Predicts the intra transform block of `plan` and adds the residual of `block`. A palette block takes the color index of each sample from `palette_color_map`.
        fn reconstruct_intra_block(plan: &ResidualPlanePlan, step: &mut ReconStep<'_, Self>, block_decoded: &tile_payload::TileBlockDecodedState, block: tile_payload::CoeffBlock<'_>, palette_color_map: Option<&[u8]>) -> core::result::Result<(), tile_payload::GeneralIntraResidualError> => {
            step.scratch.residual.quantizer.refresh_from_tls();
            plan.reconstruct(step, block_decoded, &[(plan.plane_id, block)], palette_color_map)
        };
        /// Predicts the U and V transform blocks of the chroma `plan` and adds the residuals of `pair`, which can share a cross-chroma transform.
        fn reconstruct_intra_chroma_pair(plan: &ResidualPlanePlan, step: &mut ReconStep<'_, Self>, block_decoded: &tile_payload::TileBlockDecodedState, pair: [tile_payload::CoeffBlock<'_>; 2]) -> core::result::Result<(), tile_payload::GeneralIntraResidualError> => {
            step.scratch.residual.quantizer.refresh_from_tls();
            chroma_pair::reconstruct_chroma_pair(step, block_decoded, plan, pair)
        };
        /// Adds the residual of `blocks` to samples that hold the prediction: the one intra transform block of `plan`, or its U and V blocks that share a cross-chroma transform.
        fn add_intra_residual(plan: &ResidualPlanePlan, step: &mut ReconStep<'_, Self>, blocks: &[tile_payload::CoeffBlock<'_>]) -> core::result::Result<(), tile_payload::GeneralIntraResidualError> => {
            step.scratch.residual.quantizer.refresh_from_tls();
            match *blocks {
                [block] => plan.add_residual(step, block),
                [u, v] => chroma_pair::add_cctx_residual(step, plan, [u, v]),
                _ => Err(tile_payload::GeneralIntraResidualError::invalid_state("intra residual block count")),
            }
        };
        /// Predicts `placed`, a block without inter-intra or BAWP, from the reference planes `lists` (§ 7.13.3).
        fn predict_inter_block(backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, Self>, placed: &inter::PlacedInterBlock, lists: inter::BlockLists<'_, Self>, reference: &InterReferenceState<Self>) -> Result<()> =>
            mc::with_mc_scratch(|mc| block::prediction::reconstruct_pure_inter_block(backend, sink, placed.as_ref(), lists, reference, ByteOffset::new(0), mc));
        /// Predicts `placed`, whose inter-intra or BAWP also reads the reconstructed neighbours in `workspace`. `edges` has the decoded blocks and `enable_ibp`.
        fn predict_inter_block_with_neighbours(backend: SimdBackend, workspace: &mut CurrentFrameWorkspace<Self>, interintra: &mut block::interintra::InterIntraScratch<Self>, placed: &inter::PlacedInterBlock, edges: (&tile_payload::TileBlockDecodedState, bool), lists: inter::BlockLists<'_, Self>, reference: &InterReferenceState<Self>) -> Result<()> => {
            let bit_depth = workspace.info().bit_depth();
            mc::with_mc_scratch(|mc| block::prediction::reconstruct_placed_inter_ref(backend, interintra, workspace, placed.as_ref(), edges.0, lists, reference, bit_depth, edges.1, ByteOffset::new(0), mc))
        };
        /// Refines the motion of the compound `placed` into `units` and, with `predict`, predicts it into `sink`. `refinemv` has `use_refinemv` and whether the block codes it.
        fn predict_refined_inter_block(backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, Self>, units: &mut mc::RefinedUnits, placed: &inter::PlacedInterBlock, refinemv: (bool, bool), lists: inter::BlockLists<'_, Self>, reference: &InterReferenceState<Self>, predict: bool) -> Result<()> =>
            block::prediction::predict_refined_inter_block(backend, sink, units, placed.as_ref(), refinemv, (lists, reference), predict, ByteOffset::new(0), |_| Ok(()));
        /// Appends the temporal motion of the TIP block `placed` (§ 7.13.3.2) to `records` and, with `predict`, predicts it into `sink`.
        fn predict_tip_block(backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, Self>, scratch: &mut block::tip::TipReconstructScratch, records: &mut Vec<inter::find_mv_stack::TemporalMotionBlock>, placed: &inter::PlacedInterBlock, frame: &block::tip::TipFramePlan, temporal: &inter::find_mv_stack::TemporalMvContext, references: [inter::reference::ReferenceSamples<'_, Self>; 2], predict: bool) -> Result<()> =>
            mc::with_mc_scratch(|mc| block::tip::predict_block(backend, scratch, sink, Some(records), predict, (placed.geom(), placed.block.mv), frame, temporal, references, ByteOffset::new(0), mc));
        /// Predicts the IntraBC block `command`, which has no residual, from the samples of `workspace`.
        fn predict_intrabc_block(backend: SimdBackend, workspace: &mut CurrentFrameWorkspace<Self>, command: &block::intrabc::IntrabcReconCommand) -> Result<()> =>
            mc::with_mc_scratch(|mc| command.reconstruct(backend, &[], &[], workspace, mc, &mut ResidualWorkspace::default()));
        /// Adds the residual of an inter block to its prediction in `sink`.
        fn add_inter_residual(backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, Self>, residual: &inter::InterResidual, residual_blocks: &[inter::InterResidualBlock], residual_coeffs: &[i32], qindex: u32, luma_use_tcq: bool, use_ddt: bool, bit_depth: BitDepth) -> Result<()> => {
            if residual.blocks(residual_blocks).is_some_and(<[_]>::is_empty) { return Ok(()); }
            let mut quantizer = tile_payload::QuantizerContext::from_tls();
            tile_payload::with_residual_scratch(|scratch| inter::add_inter_residual_to_workspace_with(backend, sink, scratch, &mut quantizer, residual, residual_blocks, residual_coeffs, qindex, luma_use_tcq, use_ddt, bit_depth))
        };
    }
}

fn frozen_frame<T: ReconSample>(
    (frame, _): (Option<DecodedFrame<T>>, FrameFilterRecords),
) -> Result<DecodedFrame<T>> {
    frame.ok_or_else(lr_pipeline_state_error)
}

#[cfg(test)]
mod tests;
