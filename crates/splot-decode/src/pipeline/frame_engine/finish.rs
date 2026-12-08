// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The frame-finish phase and the end-of-walk artifact that feeds it.

use std::sync::Arc;

use splot_core::headers::frame::FrameHeaderCore;
use splot_recon::{DecodedFrame, DecodedFrameInfo, ReconSample};

use crate::Result;
use crate::bitstream::tile_payload::FrameCdfSubset;
use crate::bitstream::tile_payload::FrameSegmentIdMap;
use crate::filters::ccso::CcsoUnitGrid;
use crate::filters::deblock::DeblockQuantDeltas;
use crate::filters::wienerns_lr::recon::WienerNsLrReconSink;
use crate::pipeline::frame_progress::FrameProgress;
use crate::prediction::inter::{InterFilterInputs, TemporalMotionField};

pub(crate) struct FrameWalk<T: ReconSample> {
    pub(crate) stage: WalkStage<T>,
    pub(crate) core: Arc<FrameHeaderCore>,
    pub(crate) frame_cdfs: Arc<FrameCdfSubset>,
    pub(crate) ccso_grid: Option<std::sync::Arc<CcsoUnitGrid>>,
    pub(crate) segment_ids: Arc<FrameSegmentIdMap>,
    pub(crate) motion_field: TemporalMotionField,
}

#[expect(clippy::large_enum_variant)]
pub(crate) enum WalkStage<T: ReconSample> {
    Pending(WalkedFrame<T>),
    Complete(DecodedFrame<T>),
}

impl<T: ReconSample> WalkStage<T> {
    pub(crate) fn complete(frame: DecodedFrame<T>) -> Self {
        Self::Complete(frame)
    }
}

pub(crate) struct FilterSinkSetup {
    pub(crate) luma_width: usize,
    pub(crate) luma_height: usize,
    pub(crate) bit_depth: splot_recon::BitDepth,
    pub(crate) gdf_reference: Option<crate::filters::gdf::GdfReferenceContext>,
    pub(crate) cfl_ds_filter_index: u8,
    pub(crate) disable_loopfilters_across_tiles: bool,
    pub(crate) deblock_quant_deltas: DeblockQuantDeltas,
}

impl FilterSinkSetup {
    pub(crate) fn deferred_filter_setup<T: ReconSample>(
        self,
        info: splot_recon::DecodedFrameInfo,
        plane_sizes: [Option<splot_recon::PlaneSize>; 3],
        filter_inputs: InterFilterInputs,
        lossless_grid: Option<crate::filters::lossless::LosslessBlockGrid>,
        core: Arc<FrameHeaderCore>,
        progress: Arc<FrameProgress<T>>,
    ) -> Result<(
        crate::filters::wienerns_lr::recon::OwnedFilterSetup<T>,
        DeblockQuantDeltas,
    )> {
        let mut sink = WienerNsLrReconSink::for_deferred_filtering(
            info,
            plane_sizes,
            self.luma_width,
            self.luma_height,
            self.bit_depth,
        );
        sink.set_lossless_grid(lossless_grid);
        let (sink, disable_loopfilters_across_tiles, deblock_quant_deltas) =
            self.fill_sink(sink, filter_inputs);
        let setup = sink.into_owned_filter_setup_published(
            core,
            disable_loopfilters_across_tiles,
            progress,
        )?;
        Ok((setup, deblock_quant_deltas))
    }

    fn fill_sink<T: ReconSample>(
        self,
        mut sink: WienerNsLrReconSink<T>,
        filter_inputs: InterFilterInputs,
    ) -> (WienerNsLrReconSink<T>, bool, DeblockQuantDeltas) {
        #[cfg(feature = "block-evidence")]
        sink.set_stage_capture(filter_inputs.stage_capture);
        sink.set_gdf_reference_context(self.gdf_reference);
        sink.set_filter_records(filter_inputs.records);
        sink.set_cdef_grid(Some(filter_inputs.cdef_grid));
        sink.set_ccso_grid(filter_inputs.ccso_grid);
        sink.set_gdf_grid(filter_inputs.gdf_grid);
        sink.set_cfl_ds_filter_index(self.cfl_ds_filter_index);
        (
            sink,
            self.disable_loopfilters_across_tiles,
            self.deblock_quant_deltas,
        )
    }

    fn into_sink<T: ReconSample>(
        self,
        workspace: splot_recon::CurrentFrameWorkspace<T>,
        filter_inputs: InterFilterInputs,
    ) -> (WienerNsLrReconSink<T>, bool, DeblockQuantDeltas) {
        let sink = crate::filters::wienerns_lr::recon_final_filter_sink(
            workspace,
            self.luma_width,
            self.luma_height,
            self.bit_depth,
        );
        self.fill_sink(sink, filter_inputs)
    }

    pub(crate) fn walked_frame<T: ReconSample>(
        self,
        workspace: splot_recon::CurrentFrameWorkspace<T>,
        filter_inputs: InterFilterInputs,
        core: Arc<FrameHeaderCore>,
    ) -> WalkedFrame<T> {
        let (sink, disable_loopfilters_across_tiles, deblock_quant_deltas) =
            self.into_sink(workspace, filter_inputs);
        WalkedFrame::new(
            sink,
            core,
            disable_loopfilters_across_tiles,
            deblock_quant_deltas,
        )
    }

    pub(crate) fn frame_walk<T: ReconSample>(
        self,
        workspace: splot_recon::CurrentFrameWorkspace<T>,
        mut filter_inputs: InterFilterInputs,
        core: Arc<FrameHeaderCore>,
        frame_cdfs: Arc<FrameCdfSubset>,
        segment_ids: Arc<FrameSegmentIdMap>,
        carries_motion_field: bool,
    ) -> FrameWalk<T> {
        let ccso_grid = filter_inputs.ccso_grid.clone();
        let derived = filter_inputs.take_motion_field();
        let motion_field = if carries_motion_field {
            derived
        } else {
            TemporalMotionField::empty()
        };
        FrameWalk {
            stage: WalkStage::Pending(self.walked_frame(
                workspace,
                filter_inputs,
                Arc::clone(&core),
            )),
            core,
            frame_cdfs,
            ccso_grid,
            segment_ids,
            motion_field,
        }
    }
}

pub(crate) struct WalkedFrame<T: ReconSample> {
    sink: WienerNsLrReconSink<T>,
    core: Arc<FrameHeaderCore>,
    disable_loopfilters_across_tiles: bool,
    deblock_quant_deltas: DeblockQuantDeltas,
}

impl<T: ReconSample> WalkedFrame<T> {
    pub(crate) fn into_frontier(
        self,
        progress: Arc<FrameProgress<T>>,
        shell: Option<crate::filters::wienerns_lr::recon::OwnedFilterShell<T>>,
    ) -> Result<crate::filters::wienerns_lr::recon::OwnedFilterFrontier<T>> {
        let setup = self.sink.into_owned_filter_setup(
            self.core,
            self.disable_loopfilters_across_tiles,
            Some(progress),
        )?;
        crate::filters::wienerns_lr::recon::OwnedFilterFrontier::start(
            setup,
            self.deblock_quant_deltas,
            shell,
        )
    }

    pub(crate) const fn new(
        sink: WienerNsLrReconSink<T>,
        core: Arc<FrameHeaderCore>,
        disable_loopfilters_across_tiles: bool,
        deblock_quant_deltas: DeblockQuantDeltas,
    ) -> Self {
        Self {
            sink,
            core,
            disable_loopfilters_across_tiles,
            deblock_quant_deltas,
        }
    }

    pub(crate) fn info(&self) -> DecodedFrameInfo {
        self.sink.frame_info()
    }

    pub(crate) fn take_workspace(&mut self) -> Option<splot_recon::CurrentFrameWorkspace<T>> {
        self.sink.take_workspace()
    }
}

#[cfg(test)]
pub(crate) fn finish_walked_frame<T: ReconSample>(
    walked: WalkedFrame<T>,
    writer: crate::pipeline::inflight::FrameSlotWriter<T>,
) -> Result<crate::filters::wienerns_lr::FrameFilterRecords> {
    let WalkedFrame {
        sink,
        core,
        disable_loopfilters_across_tiles,
        deblock_quant_deltas,
    } = walked;
    let (frame, filter_records) = crate::test_support::with_auto_backend!(backend => {
        sink.into_filtered_frame(
            backend,
            core,
            disable_loopfilters_across_tiles,
            deblock_quant_deltas,
            None,
        )
    })?;
    writer.complete(frame.ok_or_else(crate::filters::wienerns_lr::recon::lr_pipeline_state_error)?);
    Ok(filter_records)
}

#[cfg(test)]
mod tests {
    use super::WalkedFrame;

    fn assert_send<T: Send>() {}

    #[test]
    fn walked_frame_is_send() {
        assert_send::<WalkedFrame<u8>>();
        assert_send::<WalkedFrame<u16>>();
    }
}
