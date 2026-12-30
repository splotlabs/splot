// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Evidence about the temporal units at which decoding can start (AV2 § 7.4).

use splot_core::headers::frame::{FrameHeaderCore, FrameHeaderParseStatus};
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::span::ByteOffset;
use splot_core::types::{ExtendedLayerId, GLOBAL_XLAYER_ID};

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
        (!self.missing.is_empty())
            .then_some(false)
            .or_else(|| self.complete.then_some(true))
    }
}

/// An object and the layer that carries it.
pub(crate) type LayerObject = (ExtendedLayerId, AccessDependency);

/// The evidence in the current temporal unit.
#[derive(Debug, Default)]
pub(crate) struct UnitAccess {
    /// Walk each pair in reverse. The atlas is a leaf, so following the parent
    /// record can replace the pair without discarding a pending dependency.
    sent: Vec<(LayerObject, [Option<LayerObject>; 2])>,
    layers: Vec<(ExtendedLayerId, LayerAccess)>,
}

#[derive(Debug, Default)]
struct LayerAccess {
    kind: Option<RandomAccessKind>,
    missing: Vec<AccessDependency>,
    incomplete: bool,
}

impl UnitAccess {
    pub(crate) fn note_sent(&mut self, x: ExtendedLayerId, object: AccessDependency) {
        self.sent.push(((x, object), [None; 2]));
    }

    pub(crate) fn note_record(&mut self, x: ExtendedLayerId, record: &LayerConfigurationRecord) {
        use AccessDependency::{AtlasSegment, LayerConfigurationRecord as Record};
        let (id, parent, atlas) = match record {
            LayerConfigurationRecord::Global(i) => {
                (i.global_config_record_id, None, i.global_atlas_id)
            }
            LayerConfigurationRecord::Local(i) => (
                i.local_id,
                Some(i.global_id).filter(|&id| id != 0),
                i.local_atlas_id,
            ),
            _ => return,
        };
        let parent = parent.map(|id| (GLOBAL_XLAYER_ID, Record(id)));
        let atlas = atlas.map(|id| (x, AtlasSegment(id)));
        self.sent.push(((x, Record(id)), [parent, atlas]));
    }

    /// Adds the first OBU of a frame and the objects that it uses.
    pub(crate) fn note_frame(
        &mut self,
        x: ExtendedLayerId,
        kind: Option<RandomAccessKind>,
        used: [Option<AccessDependency>; 3],
        core: Option<&FrameHeaderCore>,
    ) {
        let pos = self.layers.partition_point(|(xl, _)| *xl < x);
        if self.layers.get(pos).is_none_or(|(xl, _)| *xl != x) {
            self.layers.insert(pos, (x, LayerAccess::default()));
        }
        let layer = &mut self.layers[pos].1;
        layer.kind = layer.kind.or(kind);
        layer.incomplete |= !core.is_some_and(is_complete);
        let hdr = core.into_iter().flat_map(header_dependencies);
        let mut pending = used.into_iter().flatten().chain(hdr).rev();
        let mut links = [].iter().rev().flatten().copied();
        let sent = |k| self.sent.iter().rev().find(|e| e.0 == k);
        while let Some((x, obj)) = links.next().or_else(|| pending.next().map(|o| (x, o))) {
            let is_rec = matches!(obj, AccessDependency::LayerConfigurationRecord(_));
            match sent((x, obj)).or_else(|| is_rec.then(|| sent((GLOBAL_XLAYER_ID, obj)))?) {
                Some((_, uses)) if is_rec => links = uses.iter().rev().flatten().copied(),
                None if !layer.missing.contains(&obj) => layer.missing.push(obj),
                _ => {}
            }
        }
        if let Some(id) = core.and_then(|c| u32::try_from(c.long_term_id?).ok()) {
            self.note_sent(x, AccessDependency::LongTermFrame(id));
        }
    }

    /// Returns the evidence of a complete unit and clears it.
    pub(crate) fn take(&mut self, unit_offset: ByteOffset) -> Vec<RandomAccess> {
        self.sent.clear();
        self.layers
            .drain(..)
            .filter_map(|(layer, a)| {
                Some(RandomAccess {
                    layer,
                    kind: a.kind?,
                    unit_offset,
                    missing: a.missing,
                    complete: !a.incomplete,
                })
            })
            .collect()
    }
}

/// The objects that only the parsed frame header names.
fn header_dependencies(
    core: &FrameHeaderCore,
) -> impl DoubleEndedIterator<Item = AccessDependency> {
    let grain = core.film_grain.filter(|g| g.apply_grain);
    core.ref_long_term_ids
        .iter()
        .map(|&id| AccessDependency::LongTermFrame(id))
        .chain(grain.and_then(|g| g.fgm_id.map(AccessDependency::FilmGrainModel)))
}

/// Whether the parser read the header up to its last reference to another object.
pub(crate) const fn is_complete(core: &FrameHeaderCore) -> bool {
    use FrameHeaderParseStatus as S;
    matches!(
        core.status,
        S::IntraHeaderComplete | S::InterHeaderComplete | S::ShowExistingFrameComplete
    )
}
