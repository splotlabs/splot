// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Evidence about the temporal units at which decoding can start (AV2 § 7.4).

use splot_core::headers::frame::{FrameHeaderCore, FrameHeaderParseStatus};
use splot_core::span::ByteOffset;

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

/// An object that a random access frame uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum AccessDependency {
    /// The sequence header with this ID.
    SequenceHeader(u32),
    /// The multi-frame header with this ID.
    MultiFrameHeader(u32),
    /// The layer configuration record that the sequence header names.
    LayerConfigurationRecord(u8),
    /// The film grain model in this slot.
    FilmGrainModel(u8),
    /// The decoded reference frame with this long-term ID.
    LongTermFrame(u32),
}

/// What a decoder needs to start decoding one extended layer at a temporal unit.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RandomAccess {
    /// The random access process.
    pub kind: RandomAccessKind,
    /// Offset of the first OBU of the temporal unit, where a decoder starts to read.
    pub unit_offset: ByteOffset,
    /// The objects that the frame uses and that do not precede it in the temporal unit. A
    /// sequence header from [`Parser::provide_sequence_header`](crate::Parser) is not in the list.
    pub missing: Vec<AccessDependency>,
    /// Whether the parser could read all the references of the frame. When this is `false`, the
    /// frame can need objects that are not in the list.
    pub complete: bool,
}

impl RandomAccess {
    /// Whether the temporal unit and the supplied sequence headers are sufficient to start
    /// decoding. `None` when the parser could not read all the references of the frame.
    pub fn is_sufficient(&self) -> Option<bool> {
        match (self.missing.is_empty(), self.complete) {
            (false, _) => Some(false),
            (true, true) => Some(true),
            (true, false) => None,
        }
    }
}

/// The objects that only the parsed frame header names.
pub(crate) fn header_dependencies(core: &FrameHeaderCore) -> Vec<AccessDependency> {
    let mut used: Vec<_> = core
        .ref_long_term_ids
        .iter()
        .map(|&id| AccessDependency::LongTermFrame(id))
        .collect();
    let grain = core.intra_tail.as_ref().map(|t| t.film_grain);
    let grain = grain.or_else(|| core.inter_tail.as_ref().map(|t| t.film_grain));
    if let Some(slot) = grain.filter(|g| g.apply_grain).and_then(|g| g.fgm_id) {
        used.push(AccessDependency::FilmGrainModel(slot));
    }
    used
}

/// Whether the parser read the header up to its last reference to another object.
pub(crate) const fn is_complete(core: &FrameHeaderCore) -> bool {
    matches!(
        core.status,
        FrameHeaderParseStatus::IntraHeaderComplete | FrameHeaderParseStatus::InterHeaderComplete
    )
}
