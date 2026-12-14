// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Temporal and embedded layer validation for coded inter, SEF, and TIP frames (§ 6.2.2 / § 6.17.2).

use splot_core::annexb::ObuEnvelope;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::obu::ObuHeader;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, TemporalLayerId};

use super::{ReferenceMetadata, malformed_frame_header};
use crate::Result;

macro_rules! ld_fn {
    ($( $v:vis fn $n:ident($($p:tt)*) -> $r:ty $b:block )*) => { $( $v fn $n($($p)*) -> $r $b )* };
}

impl ReferenceMetadata {
    ld_fn! {
        pub fn slot_tlayer_id(&self, s: usize) -> Option<TemporalLayerId> { self.header_state.slot_facts_or_default(s).map(|f| TemporalLayerId::from_bits(f.tlayer_id)) }
        pub fn slot_mlayer_id(&self, s: usize) -> Option<EmbeddedLayerId> { self.header_state.slot_facts_or_default(s).map(|f| EmbeddedLayerId::from_bits(f.mlayer_id)) }
    }
}

ld_fn! {
    pub(super) fn validate_obu_layer_ids(env: ObuEnvelope<'_>, seq: &SequenceHeader, fi: Option<usize>) -> Result<()> {
        let (h, g) = (env.header, &seq.general);
        if h.embedded_layer_id > g.max_mlayer_id {
            return Err(malformed_frame_header(env.offset, fi, "6.2.2", format!("OBU mlayer_id {} exceeds max_mlayer_id {}", h.embedded_layer_id.get(), g.max_mlayer_id.get())));
        }
        if h.temporal_layer_id > g.max_tlayer_id {
            return Err(malformed_frame_header(env.offset, fi, "6.2.2", format!("OBU temporal_layer_id {} exceeds max_tlayer_id {}", h.temporal_layer_id.get(), g.max_tlayer_id.get())));
        }
        Ok(())
    }
    fn validate_slot_layer_dependencies(h: ObuHeader, si: usize, kind: &str, seq: &SequenceHeader, r: &ReferenceMetadata, off: ByteOffset, fi: Option<usize>) -> Result<()> {
        if let Some(sm) = r.slot_mlayer_id(si) && !seq.general.mlayer_dependency_map.depends_on(h.embedded_layer_id, sm) {
            return Err(malformed_frame_header(off, fi, "6.17.2", format!("{kind} slot {si} has embedded layer {} disallowed by MLayerDependencyMap for embedded layer {}", sm.get(), h.embedded_layer_id.get())));
        }
        if let Some(st) = r.slot_tlayer_id(si) && !seq.general.tlayer_dependency_map.depends_on(h.embedded_layer_id, h.temporal_layer_id, st) {
            return Err(malformed_frame_header(off, fi, "6.17.2", format!("{kind} slot {si} has temporal layer {} disallowed by TLayerDependencyMap for temporal layer {}", st.get(), h.temporal_layer_id.get())));
        }
        Ok(())
    }
    pub(super) fn validate_sef_layer_dependency(h: ObuHeader, core: &FrameHeaderCore, seq: &SequenceHeader, r: &ReferenceMetadata, off: ByteOffset, fi: Option<usize>) -> Result<()> {
        let Some(slot) = core.frame_to_show_map_idx else { return Ok(()) };
        let si = usize::try_from(slot).unwrap_or(usize::MAX);
        if !r.header_state.is_valid(si) {
            return Err(malformed_frame_header(off, fi, "6.17.2", format!("show-existing-frame reference slot {slot} is not valid")));
        }
        validate_slot_layer_dependencies(h, si, "show-existing-frame", seq, r, off, fi)
    }
    pub(super) fn validate_inter_layer_dependencies(h: ObuHeader, core: &FrameHeaderCore, seq: &SequenceHeader, r: &ReferenceMetadata, off: ByteOffset, fi: Option<usize>) -> Result<()> {
        if core.frame_is_intra == Some(true) { return Ok(()); }
        let Some(inter) = core.inter.as_ref() else { return Ok(()) };
        let count = usize::try_from(inter.num_total_refs.unwrap_or(0)).unwrap_or(usize::MAX);
        for &slot in inter.ref_frame_idx.iter().take(count) {
            if r.header_state.is_valid(slot as usize) {
                validate_slot_layer_dependencies(h, slot as usize, "reference", seq, r, off, fi)?;
            }
        }
        Ok(())
    }
}
