// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Internal AV2 syntax, context, and reconstruction primitives shared between `splot-decode` and `splot-encode`. Not part of the stable public API. The encoder calls the methods of [`CodecSample`] and the `*_u16` functions, because a generic function would be compiled again in `splot-encode`.

use std::sync::Arc;

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::simd::SimdBackend;
use splot_core::span::ByteOffset;
use splot_recon::{DecodedFrame, FramePlaneSamples, ReconSample};

use crate::Result;
use crate::filters::deblock::DeblockQuantDeltas;
use crate::filters::wienerns_lr::{
    FrameFilterRecords, recon::WienerNsLrReconSink, recon::lr_pipeline_state_error,
};
use crate::prediction::inter::{
    FrameDecodeGeometry, InterDecodeScratch, InterReferenceState, block::tip,
};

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
    ($(#[$meta:meta])* pub trait CodecSample { $($(#[$doc:meta])* fn $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty => $body:expr;)* }) => {
        $(#[$meta])*
        pub trait CodecSample: ReconSample { $($(#[$doc])* fn $name($($arg: $ty),*) -> $ret;)* }
        impl CodecSample for u8 { $(fn $name($($arg: $ty),*) -> $ret { $body })* }
        impl CodecSample for u16 { $(fn $name($($arg: $ty),*) -> $ret { $body })* }
    };
}
codec_sample! {
    /// A sample type of coded frames, with the decoder stages that the encoder runs on its samples.
    ///
    /// The methods are compiled in this crate for each sample type. [`ReconSample`] seals the trait.
    pub trait CodecSample {
        /// Runs the loop filters of the frame `core` (§ 7.2) on the samples of `sink`.
        fn filter_frame(backend: SimdBackend, sink: WienerNsLrReconSink<Self>, core: Arc<FrameHeaderCore>, disable_loopfilters_across_tiles: bool, deblock_quant_deltas: DeblockQuantDeltas) -> Result<DecodedFrame<Self>> =>
            sink.into_filtered_frame(backend, core, disable_loopfilters_across_tiles, deblock_quant_deltas, None).and_then(frozen_frame);
        /// Runs only the loop restoration of the frame `core` on the post-CDEF/CCSO samples of `sink`, with the § 7.20.2 rows outside a stripe from `deblocked`.
        fn restore_frame(backend: SimdBackend, sink: WienerNsLrReconSink<Self>, core: FrameHeaderCore, disable_loopfilters_across_tiles: bool, deblocked: &DecodedFrame<Self>) -> Result<DecodedFrame<Self>> =>
            sink.into_restored_frame(backend, core, disable_loopfilters_across_tiles, deblocked).and_then(frozen_frame);
        /// Predicts the `TIP_FRAME_AS_OUTPUT` frame `core` (§ 7.10.6) from `reference`.
        fn tip_output(backend: SimdBackend, sequence: &SequenceHeader, core: &FrameHeaderCore, reference: &InterReferenceState<Self>, geometry: FrameDecodeGeometry) -> Result<DecodedFrame<Self>> =>
            tip::reconstruct_output(backend, &mut InterDecodeScratch::default(), FramePlaneSamples::default(), sequence, core, reference, geometry, ByteOffset::new(0)).map(|(frame, _)| frame);
    }
}

fn frozen_frame<T: ReconSample>(
    (frame, _): (Option<DecodedFrame<T>>, FrameFilterRecords),
) -> Result<DecodedFrame<T>> {
    frame.ok_or_else(lr_pipeline_state_error)
}
