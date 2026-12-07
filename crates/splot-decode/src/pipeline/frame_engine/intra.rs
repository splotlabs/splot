// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra (key / intra-only) frame decode through the unified block engine.
//!
//! An intra frame runs the same shared block walk as inter frames
//! (`decode_inter_blocks`) with a null reference set (`num_total_refs == 0`), so
//! every block takes the `is_inter == 0` arm and reconstructs through the shared
//! general-intra block parser. The
//! frame-level loop filters run through the same shared `into_filtered_frame` sink
//! as the inter path (deblock, then CDEF over the walk-parsed strength grid, then
//! CCSO and loop-restoration), so intra and inter share one final-filter stage.

use splot_core::annexb::ObuEnvelope;
use splot_core::headers::frame::{FrameHeaderCore, InterpolationFilter};
use splot_core::headers::sequence::SequenceHeader;
use splot_recon::{BitDepth, CurrentFrameWorkspace, QmFrameLevels, ReconSample};

use crate::bitstream::tile_payload::{FrameQmScope, FrameQuantizerDeltasScope};
use crate::pipeline::frame_engine::finish::{FilterSinkSetup, FrameWalk};
use crate::pipeline::{
    TileFactsKind, deblock_quant_deltas, derive_tile_plan_with, ensure_runtime_limits,
    unsupported_at,
};
use crate::prediction::inter::{
    InterBlockDecodeOutput, InterReferenceState, decode_inter_blocks, effective_quantizer_deltas,
};
use crate::{DecodeOptions, DecodePlannedObu, Result};

#[expect(clippy::too_many_arguments)]
pub(crate) fn walk_intra_frame<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    scratch: &mut crate::prediction::inter::InterDecodeScratch<T>,
    candidate: &DecodePlannedObu,
    bytes: crate::bitstream::byte_stream::SourceBytes<'_>,
    frame_envelope: ObuEnvelope<'_>,
    core: std::sync::Arc<FrameHeaderCore>,
    sequence: &SequenceHeader,
    options: &DecodeOptions,
    bit_depth: BitDepth,
    products: &mut crate::prediction::inter::FrameProductWriters,
) -> Result<FrameWalk<T>> {
    let offset = frame_envelope.offset;
    let frame_size = core.frame_size.ok_or_else(|| {
        unsupported_at(
            "frame_engine_intra_missing_frame_size",
            offset,
            "intra frame decode requires a parsed frame size",
        )
    })?;
    let frame_width = frame_size.width as usize;
    let frame_height = frame_size.height as usize;
    let geometry =
        crate::prediction::inter::FrameDecodeGeometry::new(&core, sequence, bit_depth, true)?;
    let quantization = core.quantization_params.ok_or_else(|| {
        unsupported_at(
            "frame_engine_intra_missing_base_q",
            offset,
            "intra frame decode requires a parsed base_q_idx",
        )
    })?;
    let quantizer_deltas =
        effective_quantizer_deltas(sequence, &quantization).ok_or_else(|| {
            unsupported_at(
                "frame_engine_intra_missing_sequence_quant",
                offset,
                "intra frame decode requires parsed sequence quantizer offsets",
            )
        })?;
    let luma_use_tcq = core
        .lossless_info
        .as_ref()
        .is_some_and(|lossless| lossless.allow_tcq);
    let tile_plan = derive_tile_plan_with(
        candidate,
        bytes,
        sequence,
        &core,
        options,
        TileFactsKind::Intra,
        None,
        &mut scratch.payload,
    )?;
    let tile_size = tile_plan
        .work_units()
        .iter()
        .map(crate::bitstream::tile_payload::DecodeTileWorkUnit::tile_size)
        .max()
        .ok_or_else(|| {
            unsupported_at(
                "frame_engine_intra_tile_work_units",
                offset,
                "intra frame decode requires at least one tile work unit",
            )
        })?;
    ensure_runtime_limits(
        options.limits(),
        frame_size.width,
        frame_size.height,
        tile_size,
        bit_depth,
        sequence.general.chroma_format_idc,
    )?;
    let mut recycled = scratch.pooled_planes();
    let workspace = CurrentFrameWorkspace::<T>::new_recycled_for_frame(
        geometry.info(),
        scratch.kernels(),
        &mut recycled,
        core.refresh_frame_flags != Some(0),
    )?; // § 7.11 writes every coded sample before any read

    let reference = InterReferenceState::<T>::empty().map_err(|_| {
        unsupported_at(
            "frame_engine_intra_reference_store",
            offset,
            "intra frame decode requires a reference store",
        )
    })?;

    let _quantizer_delta_scope = FrameQuantizerDeltasScope::install(quantizer_deltas);
    let _qm_scope = FrameQmScope::install(build_frame_qm_levels(&core));

    let InterBlockDecodeOutput {
        workspace,
        frame_cdfs,
        filter_inputs,
        segment_ids,
    } = decode_inter_blocks::<T>(
        backend,
        scratch,
        tile_plan,
        sequence,
        &core,
        options,
        crate::prediction::inter::InterBlockFacts {
            geometry,
            frame_interpolation_filter: InterpolationFilter::Eighttap,
            num_total_refs: 0,
            reference_select: false,
            num_same_ref_compound: 0,
            luma_use_tcq,
            residual_use_ddt: false,
        },
        &[],
        &reference,
        workspace,
        products,
    )?;

    let setup = FilterSinkSetup {
        luma_width: frame_width,
        luma_height: frame_height,
        bit_depth,
        gdf_reference: None,
        cfl_ds_filter_index: sequence
            .intra
            .as_ref()
            .map_or(0, |intra| intra.cfl_ds_filter_index),
        disable_loopfilters_across_tiles: sequence
            .filter
            .is_some_and(|filter| filter.disable_loopfilters_across_tiles),
        deblock_quant_deltas: deblock_quant_deltas(sequence, &core),
    };
    Ok(setup.frame_walk(
        workspace,
        filter_inputs,
        core,
        frame_cdfs,
        segment_ids,
        false,
    ))
}

pub fn build_frame_qm_levels(core: &FrameHeaderCore) -> Option<QmFrameLevels> {
    let qm = core.setup_qm_params.filter(|qm| qm.using_qmatrix)?;
    let levels_le8 = core
        .lossless_info
        .as_ref()
        .map_or([[0u8; 3]; 16], |lossless| lossless.seg_qm_levels);
    Some(QmFrameLevels {
        levels_gt8: [qm.levels[0].qm_y, qm.levels[0].qm_u, qm.levels[0].qm_v],
        levels_le8,
    })
}

#[cfg(test)]
#[path = "intra_tests.rs"]
mod tests;
