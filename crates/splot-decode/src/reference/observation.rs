// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Streaming observations of the decoder's reference buffer.

use parking_lot::Mutex;
use splot_core::headers::frame::{FrameHeaderCore, FrameSize, RefIdxBuf};
use splot_core::types::ObuType;

use crate::pipeline::frame_store::{DecodeObserver, FrameStore};
use crate::prediction::inter::{mv_scaling::reference_is_scaled, named_pixel_reference_slots};
use crate::reference::buffer::{FrameRefUpdate, RuntimeReferenceBuffer};
use crate::{EmbeddedLayerId, ExtendedLayerId, PictureProvenance, TemporalLayerId};

pub_structs! {
    /// A reference picture available in a decoder buffer slot.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct ReferencePicture {
        pub provenance: PictureProvenance, pub embedded_layer_id: EmbeddedLayerId,
        pub temporal_layer_id: TemporalLayerId, pub frame_size: FrameSize,
        pub long_term_id: Option<u32>, pub restricted_order_hint: bool,
    }
    /// Reference buffer state at one point in decoder order.
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct ReferenceSnapshot { pub slots: Vec<ReferenceSlotState> }
    /// The frame-level list of candidate prediction references.
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct ReferenceMapping { pub origin: ReferenceMappingOrigin, pub slots: RefIdxBuf }
    /// Reference state observed when the decoder admits a coded frame.
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct ReferenceFrameEvent {
        pub frame: PictureProvenance, pub obu_type: ObuType,
        pub extended_layer_id: ExtendedLayerId, pub embedded_layer_id: EmbeddedLayerId,
        pub temporal_layer_id: TemporalLayerId, pub frame_size: FrameSize,
        pub before: ReferenceSnapshot, pub after: ReferenceSnapshot,
        pub refresh_frame_flags: u32, pub resets_sequence: bool,
        pub allowed_input_slots: Option<u32>, pub mapping: Option<ReferenceMapping>,
        pub bridge_slot: Option<u32>, pub scaled_slots: u32, pub required_long_term_ids: Vec<u32>,
    }
    pub(crate) struct CaptureReferences {
        publish: Box<dyn Fn(ReferenceFrameEvent) + Send + Sync>,
        before: Mutex<Option<ReferenceSnapshot>>,
    }
}
pub_enums! {
    /// A slot's state in the active extended layer's decoder reference buffer.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum ReferenceSlotState { Empty, Invalid, Unavailable, Retained(ReferencePicture) }
    /// Where the frame's reference list gets its slot indices.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum ReferenceMappingOrigin { Signaled, Derived, Bridge }
}
impl ReferenceMapping {
    pub(crate) fn from_core(core: &FrameHeaderCore) -> Option<Self> {
        let inter = core.inter.as_ref()?;
        if inter.ref_frame_idx.is_empty() {
            return None;
        }
        let origin = if core.is_bridge {
            ReferenceMappingOrigin::Bridge
        } else if inter.explicit_ref_frame_map? {
            ReferenceMappingOrigin::Signaled
        } else {
            ReferenceMappingOrigin::Derived
        };
        Some(Self {
            origin,
            slots: inter.ref_frame_idx.clone(),
        })
    }
}
impl CaptureReferences {
    pub(crate) fn new(publish: impl Fn(ReferenceFrameEvent) + Send + Sync + 'static) -> Self {
        Self {
            publish: Box::new(publish),
            before: Mutex::new(None),
        }
    }
}
impl DecodeObserver for CaptureReferences {
    fn capture_input(&self, reference: &RuntimeReferenceBuffer, frames: &FrameStore) {
        *self.before.lock() = Some(reference.snapshot(frames));
    }
    fn publish_update(
        &self,
        frames: &FrameStore,
        frame_index: usize,
        reference: &RuntimeReferenceBuffer,
        core: &FrameHeaderCore,
        update: &FrameRefUpdate<'_>,
    ) {
        let (Some(frame), Some(before)) = (frames.get(frame_index), self.before.lock().take())
        else {
            return;
        };
        let mut scaled_slots = 0;
        for slot in named_pixel_reference_slots(core) {
            if let Some(ReferenceSlotState::Retained(picture)) = before.slots.get(slot as usize)
                && reference_is_scaled(
                    picture.frame_size.width as i32,
                    picture.frame_size.height as i32,
                    update.facts.width as i32,
                    update.facts.height as i32,
                )
            {
                scaled_slots |= 1 << slot;
            }
        }
        (self.publish)(ReferenceFrameEvent {
            frame: frame.provenance,
            obu_type: core.obu_type,
            extended_layer_id: frame.extended_layer_id,
            embedded_layer_id: frame.embedded_layer_id,
            temporal_layer_id: frame.temporal_layer_id,
            frame_size: FrameSize::new(update.facts.width, update.facts.height),
            before,
            after: reference.snapshot(frames),
            refresh_frame_flags: update.refresh_frame_flags,
            resets_sequence: core.obu_type == ObuType::ClosedLoopKey,
            allowed_input_slots: reference.allowed_input_slots(),
            mapping: ReferenceMapping::from_core(core),
            bridge_slot: core.bridge_frame_ref_idx,
            scaled_slots,
            required_long_term_ids: core.ref_long_term_ids.clone(),
        });
    }
}
