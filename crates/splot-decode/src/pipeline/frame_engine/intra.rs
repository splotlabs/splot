// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra (key / intra-only) frame decode through the unified block engine.

use splot_core::annexb::ObuEnvelope;
use splot_core::headers::frame::{FrameHeaderCore, InterpolationFilter};
use splot_core::headers::sequence::SequenceHeader;
use splot_recon::{BitDepth, CurrentFrameWorkspace, QmFrameLevels, ReconSample};

use crate::bitstream::tile_payload::{DecodeTileWorkUnit, FrameQmScope, FrameQuantizerDeltasScope};
use crate::pipeline::frame_engine::finish::{FilterSinkSetup, FrameWalk};
use crate::pipeline::{
    TileFactsKind, deblock_quant_deltas, derive_tile_plan_with, ensure_runtime_limits,
    unsupported_at,
};
use crate::prediction::inter::{
    FrameDecodeGeometry, FrameProductWriters, InterBlockDecodeOutput, InterBlockFacts,
    InterDecodeScratch, decode_inter_blocks, effective_quantizer_deltas,
};
use crate::{DecodeOptions, DecodePlannedObu, Result};

def_fns! {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn walk_intra_frame[T: ReconSample](be: splot_core::simd::SimdBackend, scratch: &mut InterDecodeScratch<T>, cand: &DecodePlannedObu, bytes: crate::bitstream::byte_stream::SourceBytes<'_>, env: ObuEnvelope<'_>, core: std::sync::Arc<FrameHeaderCore>, seq: &SequenceHeader, options: &DecodeOptions, bd: BitDepth, products: &mut FrameProductWriters) -> Result<FrameWalk<T>> => {
        let off = env.offset;
        let err = |reason, msg| unsupported_at(reason, off, msg);
        let sz = core.frame_size.ok_or_else(|| err("frame_engine_intra_missing_frame_size", "intra frame decode requires a parsed frame size"))?;
        let geometry = FrameDecodeGeometry::new(&core, seq, bd, true)?;
        let quant = core.quantization_params.ok_or_else(|| err("frame_engine_intra_missing_base_q", "intra frame decode requires a parsed base_q_idx"))?;
        let qdeltas = effective_quantizer_deltas(seq, &quant).ok_or_else(|| err("frame_engine_intra_missing_sequence_quant", "intra frame decode requires parsed sequence quantizer offsets"))?;
        let plan = derive_tile_plan_with(cand, bytes, seq, &core, options, TileFactsKind::Intra, None, &mut scratch.payload)?;
        let tile_size = plan.work_units().iter().map(DecodeTileWorkUnit::tile_size).max().ok_or_else(|| err("frame_engine_intra_tile_work_units", "intra frame decode requires at least one tile work unit"))?;
        ensure_runtime_limits(options.limits(), sz.width, sz.height, tile_size, bd, seq.general.chroma_format_idc)?;
        let mut recycled = scratch.pooled_planes();
        let ws = CurrentFrameWorkspace::<T>::new_recycled_for_frame(geometry.info(), scratch.kernels(), &mut recycled, core.refresh_frame_flags != Some(0))?; // § 7.11 writes every coded sample before any read
        let reference = super::super::empty_key_reference::<T>(off)?;
        let _qd_scope = FrameQuantizerDeltasScope::install(qdeltas);
        let _qm_scope = FrameQmScope::install(build_frame_qm_levels(&core));
        let facts = InterBlockFacts {
            geometry, frame_interpolation_filter: InterpolationFilter::Eighttap, num_total_refs: 0,
            reference_select: false, num_same_ref_compound: 0,
            luma_use_tcq: core.lossless_info.as_ref().is_some_and(|ll| ll.allow_tcq), residual_use_ddt: false,
        };
        let InterBlockDecodeOutput { workspace, frame_cdfs, filter_inputs, segment_ids } = decode_inter_blocks::<T>(be, scratch, plan, seq, &core, options, facts, &[], &reference, ws, products)?;
        let setup = FilterSinkSetup {
            luma_width: sz.width as usize, luma_height: sz.height as usize, bit_depth: bd, gdf_reference: None,
            cfl_ds_filter_index: seq.intra.as_ref().map_or(0, |intra| intra.cfl_ds_filter_index),
            disable_loopfilters_across_tiles: seq.filter.is_some_and(|flt| flt.disable_loopfilters_across_tiles),
            deblock_quant_deltas: deblock_quant_deltas(seq, &core),
        };
        Ok(setup.frame_walk(workspace, filter_inputs, core, frame_cdfs, segment_ids, false))
    };

    /// Build frame-level quantization matrix levels when `using_qmatrix` is active.
    pub fn build_frame_qm_levels(core: &FrameHeaderCore) -> Option<QmFrameLevels> => {
        let qm = core.setup_qm_params.filter(|qm| qm.using_qmatrix)?;
        let levels_le8 = core.lossless_info.as_ref().map_or([[0u8; 3]; 16], |ll| ll.seg_qm_levels);
        Some(QmFrameLevels { levels_gt8: [qm.levels[0].qm_y, qm.levels[0].qm_u, qm.levels[0].qm_v], levels_le8 })
    };
}

#[cfg(test)]
#[path = "intra_tests.rs"]
mod tests;
