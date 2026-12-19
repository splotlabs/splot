// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Logical frame identities over reusable streaming metadata slots, and session state kept across decode calls.

use core::num::NonZeroUsize;
use std::sync::Arc;

use parking_lot::Mutex;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::MAX_REF_FRAMES;
use splot_core::span::ByteOffset;

use super::PipelineFrame;
use super::frame_tasks::{DecoderRowScheduler, RowPools};
use super::inflight::InflightRing;
use crate::bitstream::byte_stream::SourceBytes;
use crate::bitstream::stream_plan::tile_group_continuations;
use crate::prediction::inter::{
    FrameProductWriters, FrameProducts, MotionFieldHandle, MotionFieldLayout,
};
use crate::reference::buffer::{FrameRefUpdate, RuntimeReferenceBuffer};
use crate::support::decode_buffers::DecodeBuffers;
use crate::{
    BaseQuantizer, BaseQuantizerOrigin, CodedFrameEvent, DecodeHeaderStateError, DecodePlannedObu,
    ObuLocation, PictureProvenance, Result,
};

pub(crate) trait DecodeObserver: Send + Sync {
    #[cfg(feature = "block-evidence")]
    fn timing(&self) -> Option<&Arc<crate::block_evidence::timing::Recorder>> {
        None
    }
    fn observe_coded_frame(
        &self,
        _provenance: PictureProvenance,
        _candidate: &DecodePlannedObu,
        _bytes: SourceBytes<'_>,
        _core: &FrameHeaderCore,
        _tip_quantizer_derived: bool,
    ) {
    }
    fn capture_input(&self, _reference: &RuntimeReferenceBuffer, _frames: &FrameStore) {}
    fn publish_update(
        &self,
        _frames: &FrameStore,
        _frame_index: usize,
        _reference: &RuntimeReferenceBuffer,
        _core: &FrameHeaderCore,
        _update: &FrameRefUpdate<'_>,
    ) {
    }
}

pub(crate) struct CodedFrameObserver<F>(pub(crate) F);

impl<F: Fn(CodedFrameEvent) + Send + Sync> DecodeObserver for CodedFrameObserver<F> {
    def_fns! {
        fn observe_coded_frame(&self, prov: PictureProvenance, cand: &DecodePlannedObu, bytes: SourceBytes<'_>, core: &FrameHeaderCore, tip_qp: bool) => {
            let hdr = cand.header();
            (self.0)(CodedFrameEvent::Frame {
                coded: prov.coded, sequence_header: prov.sequence_header, extended_layer_id: hdr.extended_layer_id,
                embedded_layer_id: hdr.embedded_layer_id, temporal_layer_id: hdr.temporal_layer_id,
                base_quantizer: core.quantization_params.map(|q| BaseQuantizer {
                    index: q.base_q_idx,
                    origin: if tip_qp { BaseQuantizerOrigin::Derived }
                        else if core.is_bridge || core.inter.as_ref().is_some_and(|i| i.bru_inactive == Some(true)) { BaseQuantizerOrigin::Inherited }
                        else { BaseQuantizerOrigin::Signaled },
                }),
            });
            if hdr.obu_type.is_tile_group() {
                for (_, group) in tile_group_continuations(bytes, cand) {
                    (self.0)(CodedFrameEvent::Continuation {
                        coded: prov.coded,
                        obu: ObuLocation { user_data: prov.coded.user_data, offset: ByteOffset::new(group.offset.get() - bytes.base()) },
                    });
                }
            }
        };
    }
}

pub_structs! {
    pub(crate) struct DecodeSession {
        pub(crate) observer: Option<Box<dyn DecodeObserver>>,
        #[cfg(feature = "block-evidence")] pub(crate) block_evidence: Option<Arc<crate::block_evidence::BlockEvidenceState>>,
        pub(crate) external_atlases: crate::ExternalAtlases, frame_delay: NonZeroUsize,
        backend: splot_core::simd::ResolvedBackend, kernels: splot_recon::KernelSelection,
        rows: Option<Arc<DecoderRowScheduler>>, retained: Mutex<Option<RetainedDecode>>, detach_held: bool,
    }
    pub(super) struct RetainedDecode {
        pub(super) ring: InflightRing, pub(super) pools: RowPools, pub(super) frames: FrameStore,
        pub(super) input_scratch: crate::bitstream::byte_stream::InputScratch,
        pub(super) grain: Vec<super::frame_lifecycle::FilmGrainSlots>, pub(super) newly: Vec<usize>,
    }
    #[derive(Default)]
    pub(crate) struct FrameEntry {
        pub(super) index: usize, pub(super) frame: Option<PipelineFrame>,
        motion: Option<MotionFieldHandle>, products: Option<FrameProducts>,
        core: Option<Arc<FrameHeaderCore>>, pub(super) retired: Option<super::inflight::PipelineFrameSlot>,
    }
    pub(crate) struct FrameStore {
        pub(super) entries: Vec<FrameEntry>, count: usize, pub(super) retained_bytes: u64,
        reserved: Option<usize>, pub(super) detach_held: bool,
    }
}

impl core::fmt::Debug for DecodeSession {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DecodeSession")
            .field("frame_delay", &self.frame_delay)
            .field("backend", &self.backend.kind())
            .finish_non_exhaustive()
    }
}

impl DecodeSession {
    #[cfg(test)]
    pub(crate) fn envelope_capacity(&self) -> usize {
        self.retained
            .lock()
            .as_ref()
            .map_or(0, |s| s.input_scratch.obus.capacity())
    }
    #[cfg(test)]
    pub(crate) fn buffers(&self) -> Option<Arc<DecodeBuffers>> {
        self.retained.lock().as_ref().map(|r| r.pools.buffers())
    }

    def_fns! {
        pub(crate) fn new(frame_delay: NonZeroUsize, rows: Option<Arc<DecoderRowScheduler>>, backend: splot_core::simd::ResolvedBackend) -> Self => Self {
            frame_delay, external_atlases: crate::ExternalAtlases::default(), observer: None,
            #[cfg(feature = "block-evidence")] block_evidence: None,
            backend, kernels: splot_recon::KernelSelection::of(backend), rows, retained: Mutex::new(None), detach_held: false,
        };
        pub(crate) fn detaching_held(frame_delay: NonZeroUsize, rows: Option<Arc<DecoderRowScheduler>>, backend: splot_core::simd::ResolvedBackend) -> Self =>
            Self { detach_held: true, ..Self::new(frame_delay, rows, backend) };
        pub(super) fn observe_coded_frame(&self, prov: PictureProvenance, cand: &DecodePlannedObu, bytes: SourceBytes<'_>, core: &FrameHeaderCore, tip_qp: bool) => {
            if let Some(obs) = &self.observer { obs.observe_coded_frame(prov, cand, bytes, core, tip_qp); }
        };
        pub(crate) const fn backend(&self) -> splot_core::simd::ResolvedBackend => self.backend;
        pub(crate) fn rows(&self) -> Option<&DecoderRowScheduler> => self.rows.as_deref();
        pub(crate) const fn frame_delay(&self) -> NonZeroUsize => self.frame_delay;
        pub(super) fn take(&self) -> RetainedDecode => {
            if let Some(retained) = self.retained.lock().take() { return retained; }
            let width = self.rows().map_or(1, DecoderRowScheduler::threads);
            let depth = self.frame_delay.min(NonZeroUsize::new(width).unwrap_or(NonZeroUsize::MIN));
            let mut retained = RetainedDecode::new(depth, width, self.kernels);
            retained.frames.detach_held = self.detach_held;
            retained
        };
        pub(super) fn keep(&self, retained: RetainedDecode) => { *self.retained.lock() = Some(retained); };
    }
}

impl RetainedDecode {
    def_fns! {
        fn new(depth: NonZeroUsize, width: usize, kernels: splot_recon::KernelSelection) -> Self => {
            let buffers = DecodeBuffers::with_kernels(kernels);
            Self {
                pools: RowPools::new(depth.get(), width, &buffers), ring: InflightRing::new(depth, buffers, width),
                frames: FrameStore::new(depth.get()), input_scratch: crate::bitstream::byte_stream::InputScratch::default(),
                grain: Vec::new(), newly: Vec::new(),
            }
        };
        pub(super) fn begin(&mut self) => {
            for e in &mut self.frames.entries { if e.frame.as_ref().is_some_and(|f| f.frame.is_alias()) { e.frame = None; } }
            for e in &mut self.frames.entries { if let Some(f) = e.frame.take() { e.retired = Some(self.ring.keep_frame_planes(f.frame)); } }
            self.frames.count = 0; self.frames.retained_bytes = 0; self.frames.reserved = None;
        };
    }
}

impl FrameStore {
    def_fns! {
        pub(super) fn new(depth: usize) -> Self => Self {
            entries: (0..=2 * MAX_REF_FRAMES + depth).map(|_| FrameEntry::default()).collect(),
            count: 0, retained_bytes: 0, reserved: None, detach_held: false,
        };
        pub(super) fn ensure_capacity_for_layers(&mut self, layers: usize, depth: usize) => {
            if layers <= 1 { return; }
            let target = 2 * MAX_REF_FRAMES * layers + depth + 1;
            if self.entries.len() < target { self.entries.resize_with(target, FrameEntry::default); }
        };
        pub(crate) fn len(&self) -> usize => self.count;
        pub(super) fn try_reserve(&mut self) -> Option<usize> => {
            if self.reserved.is_none() { self.reserved = self.entries.iter_mut().position(FrameEntry::available); }
            self.reserved
        };
        pub(super) fn reserve(&mut self) -> Result<usize> => self.try_reserve().ok_or_else(|| DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        pub(super) fn take_retired(&mut self) -> Result<Option<super::inflight::PipelineFrameSlot>> => { let idx = self.reserve()?; Ok(self.entries[idx].retired.take()) };
        pub(super) fn reserve_motion(&mut self, layout: MotionFieldLayout) -> Result<MotionFieldHandle> => {
            let idx = self.reserve()?;
            let m = self.entries[idx].motion.get_or_insert_with(|| MotionFieldHandle::pending_with_layout(layout));
            m.reset_layout(layout)?;
            Ok(m.clone())
        };
        pub(super) fn settle_motion(&mut self, field: crate::prediction::inter::TemporalMotionField) -> Result<MotionFieldHandle> => {
            let m = self.reserve_motion(field.layout())?;
            m.publish(field);
            Ok(m)
        };
        pub(super) fn reserve_products(&mut self) -> Result<FrameProductWriters> => {
            let idx = self.reserve()?;
            self.entries[idx].products.get_or_insert_default().claim().ok_or_else(|| DecodeHeaderStateError::InvalidInterTileSchedulingState.into())
        };
        pub(super) fn share_core(&mut self, core: FrameHeaderCore) -> Result<Arc<FrameHeaderCore>> => {
            let idx = self.reserve()?;
            let cell = &mut self.entries[idx].core;
            match cell.as_mut().and_then(Arc::get_mut) { Some(held) => *held = core, None => *cell = Some(Arc::new(core)) }
            cell.clone().ok_or_else(|| DecodeHeaderStateError::InvalidInterTileSchedulingState.into())
        };
        pub(crate) fn get(&self, index: usize) -> Option<&PipelineFrame> =>
            self.entries.iter().find(|e| e.index == index && e.frame.is_some()).and_then(|e| e.frame.as_ref());
        pub(super) fn push(&mut self, frame: PipelineFrame) -> Result<()> => {
            let idx = self.reserve()?;
            let e = &mut self.entries[idx];
            e.index = self.count; e.frame = Some(frame);
            self.reserved = None; self.count += 1;
            Ok(())
        };
    }
}

impl FrameEntry {
    fn available(&mut self) -> bool {
        self.frame.is_none()
            && self
                .retired
                .as_ref()
                .is_none_or(super::inflight::PipelineFrameSlot::can_reuse)
            && self
                .motion
                .as_mut()
                .is_none_or(MotionFieldHandle::try_retire)
            && self.products.as_ref().is_none_or(FrameProducts::can_reuse)
    }
}

#[cfg(test)]
impl From<Vec<Option<PipelineFrame>>> for FrameStore {
    fn from(frames: Vec<Option<PipelineFrame>>) -> Self {
        Self {
            count: frames.len(),
            entries: frames
                .into_iter()
                .enumerate()
                .map(|(index, frame)| FrameEntry {
                    index,
                    frame,
                    ..FrameEntry::default()
                })
                .collect(),
            retained_bytes: 0,
            reserved: None,
            detach_held: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::simd::{SimdPolicy, resolve_backend};
    #[test]
    fn retained_decode_carries_the_session_kernel_selection() {
        for policy in [SimdPolicy::Auto, SimdPolicy::Avx2, SimdPolicy::Avx512] {
            let Ok(backend) = resolve_backend(policy) else {
                continue;
            };
            let session = DecodeSession::new(NonZeroUsize::MIN, None, backend);
            let retained = session.take();
            let selected = splot_recon::KernelSelection::of(backend);
            assert_eq!(retained.ring.kernels(), selected, "{policy:?}");
        }
    }
}
