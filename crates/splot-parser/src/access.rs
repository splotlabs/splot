// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Evidence about the temporal units at which decoding can start (AV2 § 7.4).

use splot_core::headers::frame::{FrameHeaderCore, FrameHeaderParseStatus};
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::span::ByteOffset;
use splot_core::types::{ExtendedLayerId, GLOBAL_XLAYER_ID};
use std::collections::BTreeMap;

/// The random access process that applies to an extended layer (AV2 § 7.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RandomAccessKind {
    /// The first frame unit of the layer is a closed loop key.
    ClosedLoopKey,
    /// The first frame unit of the layer is an open loop key. A decoder that starts here
    /// discards the leading frames after it.
    OpenLoopKey,
    /// The layer has a random access switch frame, which is an inter frame.
    RasFrame,
}

/// An object that the frames of a random access point use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum AccessDependency {
    /// The sequence header with this ID.
    SequenceHeader(u32),
    /// The multi-frame header with this ID.
    MultiFrameHeader(u32),
    /// The layer configuration record that the sequence header names, or the global one that a
    /// local record names.
    LayerConfigurationRecord(u8),
    /// The atlas segment that a layer configuration record names.
    AtlasSegment(u8),
    /// The film grain model in this slot.
    FilmGrainModel(u8),
    /// The decoded reference frame with this long-term ID.
    LongTermFrame(u32),
}

/// What a decoder needs to start decoding one extended layer at a temporal unit.
///
/// This includes the needs of all frames of the layer in the unit, except leading frames. It
/// does not show a reference to an earlier frame without a long-term ID, which a conforming
/// stream does not have after a random access frame.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RandomAccess {
    /// The extended layer.
    pub layer: ExtendedLayerId,
    /// The random access process.
    pub kind: RandomAccessKind,
    /// Offset of the first OBU header of the temporal unit. The length prefix of the OBU is
    /// before it, so a decoder starts to read at the offset of the unit.
    pub unit_offset: ByteOffset,
    /// The objects that a frame uses and that do not precede it in the temporal unit. A
    /// sequence header from [`Parser::provide_sequence_header`](crate::Parser) is not in the list.
    pub missing: Vec<AccessDependency>,
    /// Whether the parser could read all the references of the frames. When this is `false`, a
    /// frame can need objects that are not in the list.
    pub complete: bool,
}

impl RandomAccess {
    /// Whether the temporal unit and the supplied sequence headers are sufficient to start
    /// decoding. `None` when the parser could not read all the references of the frames.
    pub fn is_sufficient(&self) -> Option<bool> {
        match (self.missing.is_empty(), self.complete) {
            (false, _) => Some(false),
            (true, true) => Some(true),
            (true, false) => None,
        }
    }
}

/// An object and the layer that carries it.
pub(crate) type LayerObject = (ExtendedLayerId, AccessDependency);

/// The evidence in the current temporal unit.
#[derive(Debug, Default)]
pub(crate) struct UnitAccess {
    /// The objects in the unit, with the objects that each one names.
    sent: BTreeMap<LayerObject, Vec<LayerObject>>,
    layers: BTreeMap<ExtendedLayerId, LayerAccess>,
}

#[derive(Debug, Default)]
struct LayerAccess {
    kind: Option<RandomAccessKind>,
    missing: Vec<AccessDependency>,
    incomplete: bool,
}

impl UnitAccess {
    pub(crate) fn note_sent(&mut self, x: ExtendedLayerId, object: AccessDependency) {
        self.sent.insert((x, object), Vec::new());
    }

    pub(crate) fn note_record(&mut self, x: ExtendedLayerId, record: &LayerConfigurationRecord) {
        use AccessDependency::{AtlasSegment, LayerConfigurationRecord as Record};
        let (id, parent, atlas) = match record {
            LayerConfigurationRecord::Global(info) => {
                (info.global_config_record_id, None, info.global_atlas_id)
            }
            LayerConfigurationRecord::Local(info) => {
                let parent = Some(info.global_id).filter(|&id| id != 0);
                (info.local_id, parent, info.local_atlas_id)
            }
            _ => return,
        };
        let parent = parent.map(|id| (GLOBAL_XLAYER_ID, Record(id)));
        let uses = parent.into_iter();
        let uses = uses.chain(atlas.map(|id| (x, AtlasSegment(id))));
        self.sent.insert((x, Record(id)), uses.collect());
    }

    /// Adds the first OBU of a frame and the objects that it uses.
    pub(crate) fn note_frame(
        &mut self,
        x: ExtendedLayerId,
        kind: Option<RandomAccessKind>,
        mut used: Vec<AccessDependency>,
        core: Option<&FrameHeaderCore>,
    ) {
        let layer = self.layers.entry(x).or_default();
        layer.kind = layer.kind.or(kind);
        layer.incomplete |= !core.is_some_and(is_complete);
        used.extend(core.into_iter().flat_map(header_dependencies));
        let mut open: Vec<_> = used.into_iter().map(|object| (x, object)).collect();
        while let Some((x, object)) = open.pop() {
            let is_record = matches!(object, AccessDependency::LayerConfigurationRecord(_));
            let sent = self.sent.get(&(x, object));
            let global = || self.sent.get(&(GLOBAL_XLAYER_ID, object));
            if let Some(uses) = sent.or_else(|| is_record.then(global)?) {
                open.extend(uses);
            } else if !layer.missing.contains(&object) {
                layer.missing.push(object);
            }
        }
        if let Some(id) = core.and_then(|core| u32::try_from(core.long_term_id?).ok()) {
            self.note_sent(x, AccessDependency::LongTermFrame(id));
        }
    }

    /// Returns the evidence of a complete unit and clears it.
    pub(crate) fn take(&mut self, unit_offset: ByteOffset) -> Vec<RandomAccess> {
        self.sent.clear();
        let layers = core::mem::take(&mut self.layers).into_iter();
        let access = layers.filter_map(|(layer, access)| {
            Some(RandomAccess {
                layer,
                kind: access.kind?,
                unit_offset,
                missing: access.missing,
                complete: !access.incomplete,
            })
        });
        access.collect()
    }
}

/// The objects that only the parsed frame header names.
fn header_dependencies(core: &FrameHeaderCore) -> Vec<AccessDependency> {
    let mut used: Vec<_> = core
        .ref_long_term_ids
        .iter()
        .map(|&id| AccessDependency::LongTermFrame(id))
        .collect();
    let grain = [
        core.intra_tail.as_ref().map(|t| t.film_grain),
        core.inter_tail.as_ref().map(|t| t.film_grain),
        core.inter.as_ref().and_then(|i| i.tip_film_grain),
        core.bridge_film_grain,
        core.sef_film_grain,
    ];
    let grain = grain.into_iter().flatten().filter(|g| g.apply_grain);
    used.extend(grain.filter_map(|g| g.fgm_id.map(AccessDependency::FilmGrainModel)));
    used
}

/// Whether the parser read the header up to its last reference to another object.
pub(crate) const fn is_complete(core: &FrameHeaderCore) -> bool {
    matches!(
        core.status,
        FrameHeaderParseStatus::IntraHeaderComplete
            | FrameHeaderParseStatus::InterHeaderComplete
            | FrameHeaderParseStatus::ShowExistingFrameComplete
    )
}
