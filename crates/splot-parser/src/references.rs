// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reference slot updates from parsed frame headers (AV2 § 7.23).

use crate::parser::Parser;
use splot_core::annexb::ObuEnvelope;
use splot_core::headers::frame::{
    FrameHeaderCore, FrameHeaderParseStatus, FrameType, RefSlotFacts, ReferenceHeaderState,
    SavedGlobalMotionOrderHints, SavedGlobalMotionParams, is_key_or_switch,
};
use splot_core::headers::sequence::{MAX_REF_FRAMES, MLayerPresenceMap};
use splot_core::obu::ObuHeader;
use splot_core::types::{EmbeddedLayerId, ObuType};
use std::borrow::Cow;

/// The update of one coded frame, which applies when the next coded frame starts.
#[derive(Debug)]
pub(crate) struct PendingRefresh {
    pub(crate) header: ObuHeader,
    first_picture_in_tu: bool,
    update: Update,
}

#[derive(Debug)]
enum Update {
    Refresh(Box<Refresh>),
    /// A show-existing-frame header does not change the slots.
    Unchanged,
    /// The header does not show which slots the frame changes.
    Unknown,
}

#[derive(Debug)]
struct Refresh {
    clk_num_ref_frames: Option<usize>,
    switch_layers: Option<(EmbeddedLayerId, MLayerPresenceMap)>,
    flags: u32,
    key_or_switch: bool,
    slot: RefSlotFacts,
    global_motion: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams),
}

impl PendingRefresh {
    /// The update of a frame whose boundary is ambiguous.
    pub(crate) const fn unknown(obu: &ObuEnvelope<'_>, first_picture_in_tu: bool) -> Self {
        Self {
            header: obu.header,
            first_picture_in_tu,
            update: Update::Unknown,
        }
    }

    pub(crate) fn apply(self, slots: &mut ReferenceHeaderState) {
        match self.update {
            Update::Refresh(r) => {
                if let Some(count) = r.clk_num_ref_frames {
                    slots.clk_reset(count);
                }
                if let Some((mlayer, presence)) = r.switch_layers {
                    slots.restrict_for_switch(mlayer, presence);
                }
                slots.apply_refresh(r.flags, r.key_or_switch, r.slot);
                let (order_hints, params) = r.global_motion;
                slots.set_saved_gm(r.flags, r.key_or_switch, order_hints, params);
                if r.clk_num_ref_frames.is_none() {
                    slots.note_open_loop_frame(
                        self.header.embedded_layer_id,
                        self.header.obu_type,
                        self.first_picture_in_tu,
                        r.flags,
                    );
                }
            }
            Update::Unchanged => {}
            Update::Unknown => slots.poison_all(),
        }
    }
}

impl Parser {
    /// The reference slots that the syntax of this frame can use, after its switch restriction.
    pub fn references_for_frame(
        &self,
        obu: &ObuEnvelope<'_>,
        core: &FrameHeaderCore,
    ) -> Option<Cow<'_, ReferenceHeaderState>> {
        let x = obu.header.extended_layer_id;
        let slots = self.references(x)?;
        Some(
            self.active_sequence(x)
                .map_or(Cow::Borrowed(slots), |sequence| {
                    slots.with_switch_restriction(
                        core,
                        obu.header.embedded_layer_id,
                        sequence.header.general.mlayer_dependency_map.presence_map(),
                    )
                }),
        )
    }

    pub(crate) fn derive_refresh(
        &self,
        obu: &ObuEnvelope<'_>,
        first_picture_in_tu: bool,
        core: Option<&FrameHeaderCore>,
    ) -> PendingRefresh {
        use FrameHeaderParseStatus as S;
        let update = match core {
            Some(c)
                if !matches!(
                    c.status,
                    S::IntraHeaderComplete | S::InterHeaderComplete | S::ShowExistingFrameComplete
                ) =>
            {
                Update::Unknown
            }
            Some(c) if c.show_existing_frame == Some(true) => Update::Unchanged,
            Some(c) => self
                .refresh(obu, c)
                .map_or(Update::Unknown, |r| Update::Refresh(Box::new(r))),
            None => Update::Unknown,
        };
        PendingRefresh {
            header: obu.header,
            first_picture_in_tu,
            update,
        }
    }

    fn refresh(&self, obu: &ObuEnvelope<'_>, core: &FrameHeaderCore) -> Option<Refresh> {
        let (base_q_idx, delta_q_u_ac, delta_q_v_ac) = ReferenceHeaderState::effective_quantizer(
            self.references_for_frame(obu, core).as_deref(),
            core,
        )?;
        let (frame_type, size) = (core.frame_type?, core.frame_size?);
        let (num_total_refs, order_hints, params) = core.saved_global_motion_state();
        let sequence = self
            .active_sequence(obu.header.extended_layer_id)
            .map(|s| &s.header);
        let clk_num_ref_frames = (core.starts_cvs && obu.header.obu_type == ObuType::ClosedLoopKey)
            .then(|| {
                sequence
                    .and_then(|s| s.inter.as_ref())
                    .map_or(MAX_REF_FRAMES, |i| usize::from(i.num_ref_frames))
            });
        let switch_layers = (frame_type == FrameType::Switch
            && core.restricted_prediction_switch == Some(true))
        .then_some(sequence)
        .flatten()
        .map(|s| {
            let presence = s.general.mlayer_dependency_map.presence_map();
            (obu.header.embedded_layer_id, presence)
        });
        Some(Refresh {
            slot: RefSlotFacts {
                order_hint: core.order_hint?,
                order_hint_lsb: core.order_hint_lsb?,
                width: size.width,
                height: size.height,
                base_q_idx,
                delta_q_u_ac,
                delta_q_v_ac,
                implicit_output_frame: core.implicit_output_frame?,
                immediate_output_frame: core.immediate_output_frame?,
                frame_type,
                long_term_id: core.long_term_id.and_then(|id| u32::try_from(id).ok()),
                lr_frame_filter_class_counts: RefSlotFacts::lr_class_counts(
                    core.lr_params.as_ref(),
                ),
                mlayer_id: obu.header.embedded_layer_id.get(),
                tlayer_id: obu.header.temporal_layer_id.get(),
                num_total_refs,
            },
            flags: core.refresh_frame_flags?,
            key_or_switch: clk_num_ref_frames.is_some() || is_key_or_switch(frame_type),
            clk_num_ref_frames,
            switch_layers,
            global_motion: (order_hints, params),
        })
    }
}
