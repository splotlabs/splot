// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reference slot updates from parsed frame headers (AV2 § 7.23).

use crate::access::is_complete;
use crate::parser::Parser;
use splot_core::annexb::ObuEnvelope;
use splot_core::headers::frame::{
    FrameHeaderCore, FrameType, RefSlotFacts, ReferenceHeaderState, SavedGlobalMotionOrderHints,
    SavedGlobalMotionParams, is_key_or_switch,
};
use splot_core::headers::sequence::MLayerPresenceMap;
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
                slots.set_saved_gm(r.flags, r.key_or_switch, r.global_motion);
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
        let update = match core.filter(|core| is_complete(core)) {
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
        let header = &obu.header;
        let sequence = &self.active_sequence(header.extended_layer_id)?.header;
        let slot = RefSlotFacts::from_header(
            core,
            sequence,
            header.embedded_layer_id,
            header.temporal_layer_id,
            self.references_for_frame(obu, core).as_deref(),
        )?;
        let clk_num_ref_frames = (core.starts_cvs && header.obu_type == ObuType::ClosedLoopKey)
            .then(|| usize::from(sequence.inter.num_ref_frames));
        let switch_layers = (slot.frame_type == FrameType::Switch
            && core.restricted_prediction_switch == Some(true))
        .then(|| {
            let presence = sequence.general.mlayer_dependency_map.presence_map();
            (header.embedded_layer_id, presence)
        });
        Some(Refresh {
            flags: core.refresh_frame_flags?,
            key_or_switch: clk_num_ref_frames.is_some() || is_key_or_switch(slot.frame_type),
            slot,
            clk_num_ref_frames,
            switch_layers,
            global_motion: core.saved_global_motion_state(),
        })
    }
}
