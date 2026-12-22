// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bounded observations of the streaming decoder's partition and block walk.

#![expect(
    missing_docs,
    reason = "most items carry the name of a decoder stage or of an AV2 syntax element; only the others have a description"
)]

mod entropy;
mod filtering;
mod operands;
mod prediction;
mod residual;
pub(crate) mod stages;
pub(crate) mod timing;
mod transform;
pub use entropy::*;
pub use filtering::*;
pub use operands::*;
pub use prediction::*;
pub use residual::*;
pub use stages::{DecodeStage, StageEvidence, StageEvidenceStatus};
pub use timing::{DecoderStage, StageTiming, StageTimingCapture, StageTimingReport};
pub use transform::{
    BlockCoefficientDomain, BlockCoefficientMatrix, BlockCoefficientQuantization,
    BlockSecondaryTransform, BlockTransformCoefficients, BlockTransformDetails,
    BlockTransformEvidence, BlockTransformId,
};
pub(crate) use transform::{DecodedTransformUnit, TransformCoefficientContext};

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use splot_core::{obu::ObuHeader, simd::SimdBackend};
use splot_recon::{BitDepth, PlaneId, PlaneRect};

use crate::bitstream::tile_payload::{DecodeBlockFrontier, TilePartitionCall};
use crate::{EmbeddedLayerId, ExtendedLayerId, ObuLocation, PictureProvenance, TemporalLayerId};

pub use crate::encoder_syntax::Partition as BlockPartition;
pub use crate::encoder_syntax::{BlockEvidenceId, BlockEvidenceTree};

use BlockEvidenceData as D;
use BlockEvidenceKind as K;
use BlockEvidenceStatus as S;

macro_rules! def_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => { $(#[$m])* $vis const fn $n($($a)*) -> $t $b def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n($($a)*) -> $t $b def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n($($a)*) -> $t { $b } def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n($($a)*) $b def_fns! { $($r)* } };
}
pub_enums! {
    /// The structural records to collect.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockEvidenceKind {
        Partitions,
        /// Coding blocks and their motion.
        Blocks,
        PartitionsAndBlocks,
        /// Transform geometry.
        Transforms,
        /// Samples of the region from [`BlockEvidenceRequest::with_stage_samples`].
        Stages,
        /// Partitions, coding blocks, motion and transform geometry, but no stage samples.
        All,
    }
    /// The result of a capture request.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockEvidenceStatus {
        Complete,
        /// The event or byte budget ended the capture.
        Truncated,
        /// The predicate of [`BlockEvidenceRequest::with_cancellation`] ended the capture.
        Cancelled,
        /// The session ended before a coded frame matched.
        FrameNotFound,
        /// The matching frame has no block walk, or it does not offer the selected capture.
        Unavailable,
        /// Decoding failed; the records can be incomplete.
        DecodeFailed,
        AllocationFailed,
    }
    /// The facts associated with a partition or coding block.
    #[derive(Clone, Copy, Debug, PartialEq)]
    #[non_exhaustive]
    pub enum BlockEvidenceData {
        Partition(BlockPartition), Block(BlockEvidenceFacts),
        /// Resolved motion of the coding block with the same id.
        Motion(BlockMotion),
        /// A transform unit of the coding block with the same id.
        Transform(BlockTransformEvidence),
        /// Entropy totals of the coding block with the same id.
        EntropyCosts(EntropyCosts),
    }
}
impl BlockEvidenceKind {
    def_fns! {
        fn partitions(self) -> bool => matches!(self, Self::Partitions | Self::PartitionsAndBlocks | Self::All);
        fn blocks(self) -> bool => matches!(self, Self::Blocks | Self::PartitionsAndBlocks | Self::All);
        fn transforms(self) -> bool => matches!(self, Self::Transforms | Self::All);
    }
}
pub_structs! {
    #[derive(Clone, Copy)]
    struct StageSelection { plane: PlaneId, region: PlaneRect, operation: Option<DecodeStage> }
    /// Selects coded frames for one decode session.
    pub struct BlockEvidenceRequest {
        matches_coded: Box<dyn Fn(ObuLocation) -> bool + Send + Sync>, region: Option<PlaneRect>,
        max_events: usize, max_bytes: usize, frame_limit: NonZeroUsize, kind: BlockEvidenceKind,
        transform_details: Option<BlockTransformId>, transform_coefficients: bool,
        stage_samples: Option<StageSelection>, entropy: Option<BlockEntropyScope>,
        entropy_start: u64, entropy_costs: bool, cancelled: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    }
    /// Identifies a captured coded frame within the decoder's input.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockEvidenceFrame {
        pub provenance: PictureProvenance, pub extended_layer_id: ExtendedLayerId,
        pub embedded_layer_id: EmbeddedLayerId, pub temporal_layer_id: TemporalLayerId,
    }
    /// Geometry and facts for one event from the block walk.
    #[derive(Clone, Copy, Debug, PartialEq)]
    #[non_exhaustive]
    pub struct BlockEvidenceRecord {
        pub id: BlockEvidenceId,
        /// Partition that contains the node; `None` at the root and for motion and transform records.
        pub parent: Option<BlockEvidenceId>,
        /// Part inside the visible picture, in luma samples; `None` when the node lies outside.
        pub visible: Option<PlaneRect>,
        pub data: BlockEvidenceData,
    }
    /// Facts from the coding block parser.
    #[derive(Clone, Copy, Debug, PartialEq)]
    #[non_exhaustive]
    pub struct BlockEvidenceFacts {
        pub has_chroma: bool, pub segment_id: u8,
        /// Quantizer index of the block, before the adjustments for each plane.
        pub qindex: u32,
        pub prediction: BlockPrediction,
    }
    /// A bounded batch of records. Order across tiles can vary.
    #[derive(Debug)]
    #[non_exhaustive]
    pub struct BlockEvidenceReport {
        pub status: BlockEvidenceStatus,
        /// The selected frame; `None` when no frame matched.
        pub frame: Option<BlockEvidenceFrame>,
        pub records: Vec<BlockEvidenceRecord>,
        /// Grids of [`BlockEvidenceRequest::with_transform_coefficients`].
        pub coefficients: Option<BlockTransformCoefficients>,
        pub stages: Vec<StageEvidence>,
        /// Operands of [`BlockEvidenceRequest::with_prediction_sample`].
        pub prediction: Option<PredictionEvidence>,
        /// Operands of [`BlockEvidenceRequest::with_residual_sample`].
        pub residual: Option<ResidualEvidence>,
        /// Operands of a reconstruction or filter sample request.
        pub calculation: Option<SampleCalculation>,
        /// Symbols of [`BlockEvidenceRequest::with_entropy`].
        pub entropy: Option<BlockEntropyEvidence>,
    }
    #[derive(Default)]
    struct CaptureState {
        frame: Option<BlockEvidenceFrame>, frames_selected: usize, remaining_events: usize,
        remaining_bytes: usize, walking: bool, entropy: Option<BlockEntropyEvidence>,
        stopped: Option<BlockEvidenceStatus>, finished: bool, records: Vec<BlockEvidenceRecord>,
        coefficients: Option<BlockTransformCoefficients>, stages: Option<stages::StageSamples>,
        prediction: Option<PredictionEvidence>, residual: Option<ResidualEvidence>,
        ccso: Option<CcsoEvidence>, stage_depth: Option<BitDepth>,
        reports: VecDeque<BlockEvidenceReport>, last_report: Option<BlockEvidenceReport>,
    }
    pub(crate) struct BlockEvidenceState {
        request: BlockEvidenceRequest, backend: SimdBackend, state: Mutex<CaptureState>, stopped: AtomicBool,
    }
    #[derive(Clone)]
    pub(crate) struct BlockEvidenceRecorder {
        state: Arc<BlockEvidenceState>, frame_number: usize,
        visible: PlaneRect, subsampling: (bool, bool),
    }
    #[derive(Clone, Copy)]
    pub(crate) struct BlockEvidenceTile<'a> { recorder: &'a BlockEvidenceRecorder, tile: usize }
    pub(crate) struct BlockIntraEvidence<'a> {
        pub(crate) tile: BlockEvidenceTile<'a>, pub(crate) frontier: &'a DecodeBlockFrontier,
        pub(crate) parent: Option<TilePartitionCall>,
    }
}
impl BlockEvidenceRequest {
    def_fns! {
        /// Selects matching coded OBUs and an optional luma region within the given event/byte budgets.
        #[must_use] pub fn new(matches_coded: impl Fn(ObuLocation) -> bool + Send + Sync + 'static, region: Option<PlaneRect>, max_events: usize, max_bytes: usize) -> Self => {
            Self { matches_coded: Box::new(matches_coded), region, max_events, max_bytes, frame_limit: NonZeroUsize::MIN, kind: K::PartitionsAndBlocks, transform_details: None, transform_coefficients: false, stage_samples: None, entropy: None, entropy_start: 0, entropy_costs: false, cancelled: None }
        };
        fn reset_mode(mut self, kind: BlockEvidenceKind) -> Self => {
            self.kind = kind; self.transform_details = None; self.transform_coefficients = false; self.stage_samples = None; self.entropy = None; self.entropy_costs = false; self
        };
        /// Selects at most `frames` matching coded frames in decode order.
        #[must_use] pub const fn with_frame_limit(mut self, frames: NonZeroUsize) -> Self => { self.frame_limit = frames; self };
        /// Collects entropy symbols from one exact block or transform scope.
        #[must_use] pub fn with_entropy(self, scope: BlockEntropyScope) -> Self => { let kind = self.kind; Self { entropy: Some(scope), region: None, ..self.reset_mode(kind) } };
        /// Adds one [`BlockEvidenceData::EntropyCosts`] record for each coding block to the records of the kind.
        #[must_use] pub fn with_entropy_costs(self) -> Self => { let kind = self.kind; Self { entropy_costs: true, ..self.reset_mode(kind) } };
        /// Starts [`Self::with_entropy`] capture at `ordinal` in each selected frame.
        #[must_use] pub const fn with_entropy_start(mut self, ordinal: u64) -> Self => { self.entropy_start = ordinal; self };
    }
    pub_getters! {
        "Selects which records consume the budget." #[must_use] fn with_kind(self, kind: BlockEvidenceKind) -> Self => self.reset_mode(kind);
        "Selects one transform and includes its details." #[must_use] fn with_transform_details(self, transform: BlockTransformId) -> Self => Self { transform_details: Some(transform), ..self.reset_mode(K::Transforms) };
        "Selects one transform and includes its exact coefficient grids." #[must_use] fn with_transform_coefficients(self, transform: BlockTransformId) -> Self => Self { transform_coefficients: true, ..self.with_transform_details(transform) };
        "Cancels capture when the predicate returns true." #[must_use] fn with_cancellation(self, cancelled: impl Fn() -> bool + Send + Sync + 'static) -> Self => Self { cancelled: Some(Box::new(cancelled)), ..self };
    }
}
/// The receive end of an evidence capture.
pub struct BlockEvidenceCapture(pub(crate) Arc<BlockEvidenceState>);
impl BlockEvidenceCapture {
    pub_getters! {
        "Reports if capture ended. Unread reports remain available through [`Self::take`]." #[must_use] fn is_finished(&self) -> bool => self.0.state.lock().finished;
    }
    def_fns! {
        /// Takes the next available report in coded order, or `None` when none is ready.
        #[must_use] pub fn take(&self) -> Option<BlockEvidenceReport> => {
            let mut st = self.0.state.lock();
            st.reports.pop_front().or_else(|| st.last_report.take())
        };
    }
}
impl BlockEvidenceState {
    def_fns! {
        pub(crate) fn new(request: BlockEvidenceRequest, backend: SimdBackend) -> Self => {
            let state = CaptureState { remaining_events: request.max_events, remaining_bytes: request.max_bytes, ..CaptureState::default() };
            Self { request, backend, state: Mutex::new(state), stopped: AtomicBool::new(false) }
        };
        fn cancelled(&self) -> bool => self.request.cancelled.as_ref().is_some_and(|check| check());
        fn mark_stopped(&self, state: &mut CaptureState, status: BlockEvidenceStatus) => {
            state.stopped = Some(status); self.stopped.store(true, Ordering::Relaxed);
        };
        pub(crate) fn select(self: &Arc<Self>, provenance: PictureProvenance, header: ObuHeader) -> Option<Arc<Self>> => {
            let between_frames = { let st = self.state.lock(); if st.finished || st.frame.is_some() { return None; } st.frames_selected > 0 };
            if between_frames && self.cancelled() { self.complete(true, true, true); return None; }
            if !(self.request.matches_coded)(provenance.coded) { return None; }
            let st = &mut *self.state.lock();
            st.frames_selected += 1;
            self.stopped.store(false, Ordering::Relaxed);
            st.frame = Some(BlockEvidenceFrame { provenance, extended_layer_id: header.extended_layer_id, embedded_layer_id: header.embedded_layer_id, temporal_layer_id: header.temporal_layer_id });
            Some(Arc::clone(self))
        };
        pub(crate) fn start_walk(self: &Arc<Self>, visible: PlaneRect, subsampling: (bool, bool)) -> BlockEvidenceRecorder => {
            let mut st = self.state.lock();
            st.walking = true;
            if let Some(StageSelection { plane, region, .. }) = self.request.stage_samples {
                let sx = 1 << usize::from(plane != PlaneId::Y && subsampling.0);
                let sy = 1 << usize::from(plane != PlaneId::Y && subsampling.1);
                let (x0, y0) = (visible.x() / sx, visible.y() / sy);
                let (width, height) = ((visible.x() + visible.width()).div_ceil(sx) - x0, (visible.y() + visible.height()).div_ceil(sy) - y0);
                if let Ok(bounds) = PlaneRect::new(x0, y0, width, height) {
                    st.stages = intersection(bounds, region).map(|reg| stages::StageSamples::new(plane, reg, bounds));
                }
            }
            BlockEvidenceRecorder { state: Arc::clone(self), frame_number: st.frames_selected, visible, subsampling }
        };
        pub(crate) fn finish(&self, decoded: bool) => { if !self.state.lock().finished { self.complete(decoded, true, self.cancelled()); } };
        fn complete(&self, decoded: bool, session_ended: bool, cancelled: bool) => {
            let st = &mut *self.state.lock();
            if st.finished { return; }
            self.stopped.store(true, Ordering::Relaxed);
            let frame = st.frame.take();
            if session_ended && frame.is_none() && st.frames_selected > 0 && decoded && !cancelled { st.finished = true; return; }
            let (stopped, walking, entropy) = (st.stopped.take(), core::mem::take(&mut st.walking), st.entropy.take());
            let entropy_stop = entropy.as_ref().and_then(BlockEntropyEvidence::status);
            let available = if self.request.entropy.is_some() { entropy.is_some() } else if self.captures_stages() { st.stages.is_some() && st.stage_depth.is_some() } else { walking };
            let mut status = if !decoded { S::DecodeFailed } else if let Some(stop) = stopped.or(entropy_stop) { stop } else if cancelled { S::Cancelled } else if available { S::Complete } else if frame.is_some() { S::Unavailable } else { S::FrameNotFound };
            let records = core::mem::take(&mut st.records);
            st.remaining_events -= records.len();
            st.remaining_bytes -= records.capacity() * size_of::<BlockEvidenceRecord>();
            if let Some(ev) = &entropy { st.remaining_events -= ev.symbols.len(); st.remaining_bytes -= ev.symbols.capacity() * size_of::<EntropySymbol>(); }
            let coefficients = st.coefficients.take();
            if let Some(coeff) = &coefficients { st.remaining_bytes -= (coeff.quantized.capacity() + coeff.dequantized.capacity()) * size_of::<i32>(); }
            let stages = match (st.stages.take(), st.stage_depth.take()) {
                (Some(samples), Some(depth)) => {
                    st.remaining_bytes -= samples.bytes();
                    samples.finish(depth, walking, status != S::Complete).unwrap_or_else(|err| { status = err; Vec::new() })
                }
                _ => Vec::new(),
            };
            let prediction = st.prediction.take().filter(|_| status == S::Complete && stages.iter().any(|item| item.stage == DecodeStage::Prediction && item.status == StageEvidenceStatus::Applied && item.samples.len() == 1));
            let residual = st.residual.take().filter(|ev| status == S::Complete && stages.iter().any(|item| ev.matches(item)));
            let operation = self.request.stage_samples.and_then(|sel| sel.operation);
            let calculation = st.finish_calculation(operation, &stages, &mut status);
            if status == S::Complete
                && match operation {
                    Some(DecodeStage::Prediction) => prediction.is_none(),
                    Some(DecodeStage::Residual) => residual.is_none(),
                    _ => false,
                }
            {
                status = S::Unavailable;
            }
            let mut report = BlockEvidenceReport { status, frame, records, coefficients, stages, prediction, residual, calculation, entropy };
            st.finished = session_ended || st.frames_selected == self.request.frame_limit.get() || !matches!(status, S::Complete | S::Unavailable);
            if !st.finished {
                if st.reports.try_reserve(1).is_ok() { st.reports.push_back(report); return; }
                st.finished = true; report.status = S::AllocationFailed; report.prediction = None; report.residual = None; report.calculation = None;
            }
            st.last_report = Some(report);
        };
        pub(crate) fn finish_frame(&self, frame: &crate::pipeline::PipelineFrame) => {
            let active = { let st = self.state.lock(); !st.finished && st.frame.is_some_and(|cur| cur.provenance == frame.provenance) };
            if !active { return; }
            let decoded = if self.request.stage_samples.is_some() {
                match frame.wait_ready_frame() {
                    Ok(crate::pipeline::PipelineDecodedFrame::Eight(fr)) => { stages::reference(self, &fr); true }
                    Ok(crate::pipeline::PipelineDecodedFrame::Ten(fr)) => { stages::reference(self, &fr); true }
                    Err(_) => false,
                }
            } else { frame.wait_settled().is_ok() };
            self.complete(decoded, false, self.cancelled());
        };
        pub(crate) fn captures_stages(&self) -> bool => self.request.stage_samples.is_some();
        pub(crate) fn stage_capture(self: &Arc<Self>) -> Option<Arc<Self>> => self.captures_stages().then(|| Arc::clone(self));
        pub(crate) fn stage_region(&self) -> Option<(PlaneId, PlaneRect)> => (!self.stopped.load(Ordering::Relaxed)).then(|| self.state.lock().stages.as_ref().map(|st| (st.plane, st.region))).flatten();
        pub(crate) fn record_stage(&self, stage: DecodeStage, plane: PlaneId, source: PlaneRect, applied: bool, sample: impl FnMut(usize, usize) -> Option<i32>) => {
            if self.stopped.load(Ordering::Relaxed) { return; }
            let cancelled = self.cancelled();
            let st = &mut *self.state.lock();
            if st.finished || st.stopped.is_some() { return; }
            let Some(stages) = st.stages.as_mut().filter(|cur| cur.plane == plane) else { return; };
            let stop = if cancelled { Some(S::Cancelled) } else { stages.record(stage, source, applied, st.remaining_bytes, sample).err() };
            if let Some(stop) = stop { self.mark_stopped(st, stop); }
        };
        fn prepare_reference_stage(&self, plane: PlaneId, bounds: PlaneRect, depth: BitDepth) => {
            let st = &mut *self.state.lock();
            st.stage_depth = Some(depth);
            if st.stages.is_none() && let Some(StageSelection { plane: req, region, .. }) = self.request.stage_samples && req == plane && let Some(reg) = intersection(bounds, region) {
                st.stages = Some(stages::StageSamples::new(plane, reg, bounds));
            }
        };
        fn push(&self, frame_number: usize, record: &BlockEvidenceRecord, coefficients: Option<(BlockTransformId, &DecodedTransformUnit<'_>, &TransformCoefficientContext<'_>)>) => {
            let cancelled = self.cancelled();
            let st = &mut *self.state.lock();
            if st.finished || st.stopped.is_some() || st.frames_selected != frame_number { return; }
            let coeff_bytes = coefficients.map_or(0, |(id, ..)| id.coded.width().min(32) * id.coded.height().min(32) * 2 * size_of::<i32>());
            let limit = st.remaining_events.min(st.remaining_bytes.saturating_sub(coeff_bytes) / size_of::<BlockEvidenceRecord>());
            let stop = if cancelled { S::Cancelled } else if coefficients.is_some() && st.coefficients.is_some() { return; } else if st.records.len() >= limit { S::Truncated } else {
                let cur = st.records.capacity();
                let first = if coefficients.is_some() || self.request.frame_limit != NonZeroUsize::MIN { 1 } else { 32 };
                let cap = cur.saturating_mul(2).max(first).min(limit);
                if st.records.len() != cur || st.records.try_reserve_exact(cap - cur).is_ok() {
                    match coefficients.map(|(id, unit, ctx)| unit.capture_coefficients(self.backend, id, ctx)).transpose() {
                        Ok(captured) => { st.coefficients = captured; st.records.push(*record); return; }
                        Err(status) => status,
                    }
                } else { S::AllocationFailed }
            };
            self.mark_stopped(st, stop);
        };
    }
}
impl BlockEvidenceRecorder {
    def_fns! {
        pub(crate) fn tile(&self, tile: usize) -> Option<BlockEvidenceTile<'_>> => (!self.state.stopped.load(Ordering::Relaxed)).then_some(BlockEvidenceTile { recorder: self, tile });
    }
}
impl BlockEvidenceTile<'_> {
    def_fns! {
        fn node_id(self, call: TilePartitionCall) -> Option<BlockEvidenceId> => BlockEvidenceId::of_call(self.tile, call);
        pub(crate) fn record_partition(self, call: TilePartitionCall, parent: Option<TilePartitionCall>, partition: BlockPartition) => {
            let req = &self.recorder.state.request;
            if req.entropy.is_none() && req.kind.partitions() && let Some(id) = self.node_id(call) { self.record(id, parent, id.coded, D::Partition(partition)); }
        };
        pub(crate) fn record_terminal_partition(self, call: TilePartitionCall, parent: Option<TilePartitionCall>) => {
            if self.recorder.state.request.kind == K::Partitions { self.record_partition(call, parent, BlockPartition::None); }
        };
        pub(crate) fn record_block(self, frontier: &DecodeBlockFrontier, parent: Option<TilePartitionCall>, segment_id: u8, qindex: u32, prediction: BlockPrediction) => {
            if self.wants_blocks() && let Some(id) = self.block_id(frontier) {
                self.record(id, parent, id.coded, D::Block(BlockEvidenceFacts { has_chroma: frontier.has_chroma, segment_id, qindex, prediction }));
            }
        };
        pub(crate) fn wants_blocks(self) -> bool => { let req = &self.recorder.state.request; req.entropy.is_none() && req.kind.blocks() };
        pub(crate) fn wants_transforms(self) -> bool => { let req = &self.recorder.state.request; req.entropy.is_none() && req.kind.transforms() };
        fn block_id(self, frontier: &DecodeBlockFrontier) -> Option<BlockEvidenceId> => {
            let tree = if frontier.is_chroma_part() { BlockEvidenceTree::Chroma } else if frontier.is_luma_part() { BlockEvidenceTree::Luma } else { BlockEvidenceTree::Shared };
            let [bh, bw] = frontier.b_size.num_4x4();
            self.id(tree, frontier.c * 4, frontier.r * 4, bw * 4, bh * 4)
        };
        pub(crate) fn record_motion(self, tree: BlockEvidenceTree, x: usize, y: usize, width: usize, height: usize, motion: BlockMotion) => {
            if self.wants_blocks() && let Some(id) = self.id(tree, x, y, width, height) { self.record(id, None, id.coded, D::Motion(motion)); }
        };
        pub(crate) fn record_transform(self, frontier: &DecodeBlockFrontier, unit: &DecodedTransformUnit<'_>, context: &TransformCoefficientContext<'_>) => {
            let req = &self.recorder.state.request;
            let Some(id) = self.block_id(frontier) else { return; };
            let Some(mut transform) = unit.to_evidence(id, self.recorder.subsampling) else { return; };
            if let Some(selected) = req.transform_details {
                if selected != transform.id { return; }
                transform.details = Some(unit.details());
            }
            if let Some(record) = self.make_record(id, None, transform.luma_coded, D::Transform(transform)) {
                self.recorder.state.push(self.recorder.frame_number, &record, req.transform_coefficients.then_some((transform.id, unit, context)));
            }
        };
        fn id(self, tree: BlockEvidenceTree, x: usize, y: usize, w: usize, h: usize) -> Option<BlockEvidenceId> => Some(BlockEvidenceId::new(self.tile, tree, PlaneRect::new(x, y, w, h).ok()?));
        fn record(self, id: BlockEvidenceId, parent: Option<TilePartitionCall>, geometry: PlaneRect, data: D) => {
            if let Some(record) = self.make_record(id, parent, geometry, data) { self.recorder.state.push(self.recorder.frame_number, &record, None); }
        };
        fn make_record(self, id: BlockEvidenceId, parent: Option<TilePartitionCall>, geometry: PlaneRect, data: D) -> Option<BlockEvidenceRecord> => {
            if self.recorder.state.request.region.is_some_and(|reg| intersection(geometry, reg).is_none()) { return None; }
            Some(BlockEvidenceRecord { id, parent: parent.and_then(|call| self.node_id(call)), visible: intersection(geometry, self.recorder.visible), data })
        };
    }
}
impl BlockIntraEvidence<'_> {
    def_fns! {
        pub(crate) fn record(&self, prediction: BlockIntraPrediction, segment_id: u8, qindex: u32) => {
            self.tile.record_block(self.frontier, self.parent, segment_id, qindex, BlockPrediction::Intra(prediction));
        };
    }
}
def_fns! {
    fn intersection(a: PlaneRect, b: PlaneRect) -> Option<PlaneRect> => {
        let (x0, y0) = (a.x().max(b.x()), a.y().max(b.y()));
        let right = a.x().saturating_add(a.width()).min(b.x().saturating_add(b.width()));
        let bottom = a.y().saturating_add(a.height()).min(b.y().saturating_add(b.height()));
        PlaneRect::new(x0, y0, right.saturating_sub(x0), bottom.saturating_sub(y0)).ok()
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn record_storage_stays_within_the_byte_budget() {
        let limit = 33;
        let max_bytes = limit * size_of::<BlockEvidenceRecord>();
        let request = BlockEvidenceRequest::new(|_| true, None, usize::MAX, max_bytes);
        let backend = crate::test_support::test_backend();
        let state = Arc::new(BlockEvidenceState::new(request, backend));
        let area = PlaneRect::new(0, 0, 4, 4).unwrap();
        let recorder = state.start_walk(area, (false, false));
        let record = BlockEvidenceRecord {
            id: BlockEvidenceId {
                tile: 0,
                tree: BlockEvidenceTree::Shared,
                coded: area,
            },
            parent: None,
            visible: Some(area),
            data: BlockEvidenceData::Partition(BlockPartition::None),
        };
        for _ in 0..limit {
            state.push(recorder.frame_number, &record, None);
            assert!(state.state.lock().records.capacity() <= limit);
        }
        assert!(recorder.tile(0).is_some());
        state.push(recorder.frame_number, &record, None);
        assert!(recorder.tile(0).is_none());
        state.finish(true);
        let report = BlockEvidenceCapture(state).take().unwrap();
        assert_eq!(report.status, BlockEvidenceStatus::Truncated);
        assert_eq!(report.records.len(), limit);
    }
}
