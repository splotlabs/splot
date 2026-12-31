// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Error and result types for the splot decode driver.

use core::fmt;
use std::io;

use splot_core::span::ByteOffset;

use crate::bitstream::stream_plan::{DecodeSourceIssue, DecodeUnsupportedStructure};
use crate::limits::DecodeLimitError;

/// A specialized [`Result`](core::result::Result) for decode context operations.
pub type Result<T> = core::result::Result<T, DecodeError>;
const _: () = assert!(core::mem::size_of::<DecodeError>() <= 3 * core::mem::size_of::<usize>());
debug_as_display! {
    DecodeError, DecoderStateError, DecodeHeaderStateError, DecodeReferenceStateError,
    DecodeOutputError, DecodeLimitError, crate::DecodeFrameHashMismatch,
    crate::residual::pipeline::ResidualPlanError, crate::residual::pipeline::ResidualParseError,
    crate::filters::deblock::DeblockError, crate::filters::ccso::CcsoError,
    crate::filters::cdef::CdefError, crate::bitstream::extraction::ExtractionError,
    crate::decoder::ParseAtlasResamplingFilterError, crate::decoder::AtlasCompositionError
}

pub_enums! {
    /// An error from the splot decode driver.
    #[derive(thiserror::Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum DecodeError {
        #[error("cannot reserve frame queue storage: {source}")] QueueReservation { #[from] source: std::collections::TryReserveError },
        #[error("failed to start the decode threads: {source}")] Pool { #[source] source: Box<splot_parallel::ParallelError> },
        #[error("decode stream plan rejected by resource limit: {source}")] Limit { #[source] source: Box<DecodeLimitError> },
        #[error("malformed decode source: {issue}")] MalformedSource { issue: DecodeSourceIssue },
        #[error("unsupported decode stream structure: {unsupported}")] UnsupportedStructure { unsupported: DecodeUnsupportedStructure },
        #[error("unsupported decode runtime feature: {unsupported}")] UnsupportedFeature { unsupported: Box<DecodeUnsupportedFeature> },
        #[error("decode header state failed: {source}")] HeaderState { #[source] source: Box<DecodeHeaderStateError> },
        #[error("decode reconstruction failed: {source}")] Reconstruction { #[source] source: Box<splot_recon::ReconError> },
        #[error("decode reference state failed: {source}")] ReferenceState { #[source] source: Box<DecodeReferenceStateError> },
        #[error("decode output failed: {source}")] Output { #[source] source: Box<DecodeOutputError> },
        #[error("decoded frame hash mismatch: {source}")] FrameHash { #[source] source: Box<crate::DecodeFrameHashMismatch> },
        #[error("failed to read decode input: {source}")] Input { source: io::Error },
        #[error("decoder call refused: {source}")] State { #[from] source: DecoderStateError },
        #[error("unsupported SIMD backend: {source}")] UnsupportedBackend { #[from] source: splot_core::simd::UnsupportedBackendError },
        #[error("invalid temporal-layer selection: {reason}")] InvalidTemporalSelection { reason: &'static str },
        #[error("invalid embedded-layer selection: {reason}")] InvalidEmbeddedSelection { reason: &'static str },
        #[error("invalid extended-layer selection: {reason}")] InvalidExtendedSelection { reason: &'static str },
        #[error("invalid operating-point selection: {reason}")] InvalidOperatingPointSelection { reason: &'static str },
    }
    /// Why a [`crate::Decoder`] session refused a call.
    #[derive(Clone, Copy, Eq, PartialEq, thiserror::Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum DecoderStateError {
        #[error("the decoder failed earlier; flush or close the decoder")] Failed,
        #[error("the decoder is draining and takes no more data")] Draining,
    }
    /// Runtime parsed-header or derived decode-state consistency failure.
    #[derive(Clone, Eq, PartialEq, thiserror::Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum DecodeHeaderStateError {
        #[error("internal decoder state is inconsistent: {detail}")] InvalidPipelineState { detail: &'static str },
        #[error("general-intra mode state is inconsistent")] InvalidGeneralIntraModeState,
        #[error("general-intra MHCCP direction state is inconsistent")] InvalidGeneralIntraMhccpDirection,
        #[error("intra-only tile-group header state is inconsistent")] InvalidIntraOnlyTileGroupState,
        #[error("inter-frame header state is incomplete")] IncompleteInterFrame,
        #[error("inter-tile traversal state is inconsistent")] InvalidInterTileTraversalState,
        #[error("inter-tile construction state is inconsistent")] InvalidInterTileConstructionState,
        #[error("inter-tile scheduling state is inconsistent")] InvalidInterTileSchedulingState,
        #[error("inter temporal-motion state is inconsistent")] InvalidInterTemporalMotionState,
        #[error("inter TIP prediction state is inconsistent")] InvalidInterTipPredictionState,
        #[error("inter-block mode state is inconsistent")] InvalidInterBlockModeState,
        #[error("inter partition state is inconsistent")] InvalidInterPartitionState,
        #[error("inter-frame tool state is incomplete")] IncompleteInterFrameTools,
        #[error("inter-frame control region is missing")] MissingInterControlRegion,
        #[error("inter-frame coding-mode tail is missing")] MissingInterTail,
        #[error("inter-frame interpolation filter is missing")] MissingInterpolationFilter,
        #[error("inter-frame motion-vector precision is missing")] MissingInterMotionVectorPrecision,
        #[error("inter-frame interpolation filter is invalid")] InvalidInterpolationFilter,
        #[error("inter-frame display order hint is missing")] MissingDisplayOrderHint,
        #[error("show-existing-frame header state is incomplete")] IncompleteShowExistingFrame,
        #[error("TIP-output frame header state is incomplete")] IncompleteTipOutput,
        #[error("frame size is missing")] MissingFrameSize,
        #[error("frame output classification is missing")] MissingFrameOutputClassification,
        #[error("buffer-removal-timing source offset is missing")] MissingBufferRemovalTimingOffset,
        #[error("frame dimensions must be nonzero")] ZeroFrameSize,
        #[error("block geometry is inconsistent with the decoded block-size domain")] InvalidBlockGeometry,
        #[error("frame segmentation map is unavailable")] MissingSegmentIdMap,
        #[error("frame segmentation map dimensions must be nonzero, got {mi_rows}x{mi_cols}")] InvalidSegmentIdMapDimensions { mi_rows: usize, mi_cols: usize },
        #[error("frame segmentation map arithmetic overflow in {operation}: {left} * {right}")] SegmentIdMapSizeOverflow { operation: &'static str, left: usize, right: usize },
        #[error("inter-frame reference count and map are inconsistent")] InvalidInterReferenceMap,
        #[error("inter residual reconstruction state is inconsistent")] InvalidInterResidualReconstruction,
        #[error("inter coefficient entropy state is inconsistent")] InvalidInterResidualCoefficientEntropyState,
        #[error("inter coefficient state is inconsistent")] InvalidInterResidualCoefficientState,
        #[error("inter residual CCTX pair state is inconsistent")] MissingInterResidualCctxPair,
        #[error("selectable transform-record derivation state is inconsistent")] InvalidSelectableTransformRecords,
        #[error("general-intra palette entropy state is inconsistent")] InvalidGeneralIntraPaletteEntropyState,
        #[error("general-intra palette color-index state is inconsistent")] InvalidGeneralIntraPaletteColorState,
        #[error("general-intra coefficient entropy state is inconsistent")] InvalidGeneralIntraCoefficientEntropyState,
        #[error("general-intra coefficient state is inconsistent")] InvalidGeneralIntraCoefficientState,
        #[error("general-intra coefficient context state is inconsistent")] InvalidGeneralIntraCoefficientContextState,
        #[error("general-intra reconstruction state is inconsistent")] InvalidGeneralIntraReconstructionState,
        #[error("general-intra directional edge state is inconsistent")] InvalidGeneralIntraDirectionalEdgeState,
        #[error("inter warp model state is inconsistent")] InvalidInterWarpModelState,
        #[error("inter-intra wedge state is inconsistent")] InvalidInterWedgeState,
        #[error("EXTENDWARP neighbour motion state is inconsistent")] InvalidExtendWarpNeighbourState,
        #[error("GDF filter derivation state is inconsistent")] InvalidGdfFilterState,
        #[error("loop-restoration filter pipeline state is inconsistent")] InvalidLoopRestorationFilterState,
        #[error("SDP chroma block at ({mi_row}, {mi_col}) is missing collocated luma mode state")] MissingSdpLumaModeState { mi_row: usize, mi_col: usize },
    }
    /// Runtime reference-frame state consistency failure.
    #[derive(Clone, Eq, PartialEq, thiserror::Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum DecodeReferenceStateError {
        #[error("reference-list index {index} is outside the active {list_len}-entry reference map")] ReferenceListIndexOutOfRange { index: i8, list_len: usize },
        #[error("reference slot {slot} is outside the active {slot_count}-slot buffer")] SlotOutOfRange { slot: usize, slot_count: usize },
        #[error("reference slot {slot} has no stored quantizer metadata")] MissingQuantizerMetadata { slot: usize },
        #[error("reference slot {slot} has no published CDF context")] MissingCdfContext { slot: usize },
        #[error("reference slot {slot} has no saved CCSO parameters")] MissingCcsoParams { slot: usize },
        #[error("a selected TIP-output reference has no published motion field")] MissingMotionFieldPublication,
        #[error("reference slot {slot} has no published motion-field band {band}")] MissingMotionFieldBandPublication { slot: usize, band: usize },
        #[error("reference slot {slot} has no stored decoded frame")] MissingFrame { slot: usize },
        #[error("reference slot {slot} has no readable decoded-frame samples")] ReferenceSamplesUnavailable { slot: usize },
        #[error("reference slot {slot} points to decoded-frame index {frame_index}, but only {frame_count} frames are available")] FrameIndexOutOfRange { slot: usize, frame_index: usize, frame_count: usize },
        #[error("reference slot {slot} metadata size {expected_width}x{expected_height} does not match decoded-frame index {frame_index} size {actual_width}x{actual_height}")] FrameSizeMismatch { slot: usize, frame_index: usize, expected_width: u32, expected_height: u32, actual_width: usize, actual_height: usize },
        #[error("reference slot {slot} is not eligible for derive-order-hint show-existing output")] ShowExistingFrameIneligible { slot: usize },
    }
    /// Stable decode output operation that failed.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DecodeOutputOperation {
        /// Conversion of decoded frames to Y4M headers and samples.
        SerializeY4m,
        /// Write of Y4M bytes to the caller's writer.
        WriteY4mStream,
        /// Write of raw sample bytes to the caller's writer.
        WriteRawStream,
    }
    /// Output serialization or caller-writer failure from a decode API.
    #[derive(thiserror::Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum DecodeOutputError {
        #[error("{operation} failed: {source}")] Y4m { operation: DecodeOutputOperation, #[source] source: splot_recon::Y4mError },
        #[error("{operation} failed: {reason}")] InvalidFrameSet { operation: DecodeOutputOperation, reason: &'static str },
        #[error("{operation} failed: {source}")] Io { operation: DecodeOutputOperation, #[source] source: io::Error },
    }
}
pub_structs! {
    /// Unsupported runtime feature metadata.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeUnsupportedFeature {
        reason: &'static str, spec_section: &'static str,
        message: &'static str, byte_offset: Option<ByteOffset>,
    }
}
macro_rules! cold_boxed_from {
    ($($src:ty => $var:ident),+ $(,)?) => { $(impl From<$src> for DecodeError { #[cold] #[inline(never)] fn from(source: $src) -> Self { Self::$var { source: Box::new(source) } } })+ };
}
cold_boxed_from! {
    splot_parallel::ParallelError => Pool, DecodeLimitError => Limit, DecodeHeaderStateError => HeaderState,
    splot_recon::ReconError => Reconstruction, DecodeReferenceStateError => ReferenceState,
    DecodeOutputError => Output, crate::DecodeFrameHashMismatch => FrameHash,
}
impl DecodeError {
    pub(crate) const fn input(source: io::Error) -> Self {
        Self::Input { source }
    }
    pub(crate) fn reader(error: splot_core::stream_reader::ReaderError) -> Self {
        match error {
            splot_core::stream_reader::ReaderError::Io(source) => Self::Input { source },
            other => Self::input(io::Error::other(other)),
        }
    }
}
impl DecodeUnsupportedFeature {
    pub_getters! {
        "Creates unsupported runtime feature metadata." #[must_use] const fn new(reason: &'static str, spec_section: &'static str, message: &'static str, byte_offset: Option<ByteOffset>) -> Self => Self { reason, spec_section, message, byte_offset };
        "Stable unsupported reason." #[must_use] const fn reason(&self) -> &'static str => self.reason;
        "AV2 spec section associated with the rejection." #[must_use] const fn spec_section(&self) -> &'static str => self.spec_section;
        "Human-readable unsupported message." #[must_use] const fn message(&self) -> &'static str => self.message;
        "Byte offset associated with the unsupported feature, when known." #[must_use] const fn byte_offset(&self) -> Option<ByteOffset> => self.byte_offset;
    }
}
impl fmt::Display for DecodeUnsupportedFeature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.byte_offset {
            Some(offset) => write!(f, "{} at byte {}: {}", self.reason, offset, self.message),
            None => write!(f, "{}: {}", self.reason, self.message),
        }
    }
}
crate::impl_reason_labels!(pub DecodeOutputOperation {
    SerializeY4m => "serialize_y4m", WriteY4mStream => "write_y4m_stream",
    WriteRawStream => "write_raw_stream",
});
impl fmt::Display for DecodeOutputOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl DecodeOutputError {
    pub_getters! {
        "Creates a Y4M serialization output error." #[must_use] const fn y4m(operation: DecodeOutputOperation, source: splot_recon::Y4mError) -> Self => Self::Y4m { operation, source };
        "Creates an output error for a decoded frame-set shape that cannot be serialized." #[must_use] const fn invalid_frame_set(operation: DecodeOutputOperation, reason: &'static str) -> Self => Self::InvalidFrameSet { operation, reason };
        "Creates a caller-writer output error." #[must_use] const fn io(operation: DecodeOutputOperation, source: io::Error) -> Self => Self::Io { operation, source };
        "Returns the stable operation identifier." #[must_use] const fn operation(&self) -> DecodeOutputOperation => match self { Self::Y4m { operation, .. } | Self::InvalidFrameSet { operation, .. } | Self::Io { operation, .. } => *operation };
        "Returns the stable source category." #[must_use] const fn source_kind(&self) -> &'static str => match self { Self::Y4m { .. } => "y4m", Self::InvalidFrameSet { .. } => "frame_set", Self::Io { .. } => "io" };
        "Returns the underlying source error message." #[must_use] fn source_message(&self) -> String => match self { Self::Y4m { source, .. } => source.to_string(), Self::InvalidFrameSet { reason, .. } => (*reason).to_string(), Self::Io { source, .. } => source.to_string() };
    }
}
