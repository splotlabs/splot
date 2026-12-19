// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-frame-unit segmentation (AV2 § 7.3.3 / § 7.3.4 / § 7.3.5).

use splot_core::annexb::ObuEnvelope;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, XLayerSet};

/// A departure from the OBU order of a coded frame unit, at the OBU that shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructureFact {
    /// Header offset of the OBU.
    pub offset: ByteOffset,
    /// What the OBU order shows.
    pub kind: StructureKind,
}

/// The kinds of [`StructureFact`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StructureKind {
    /// The temporal unit or the stream ended before the coded frame that this OBU introduces.
    MissingCodedFrame,
    /// A content interpretation OBU is not in the first frame unit of its embedded layer.
    ContentInterpretationAfterFirstUnit,
    /// A frame unit has a second content interpretation OBU.
    RepeatedContentInterpretation,
    /// A content interpretation OBU follows a later region of its frame unit.
    LateContentInterpretation,
    /// A multi-frame header follows a later region of its frame unit.
    LateMultiFrameHeader,
    /// Suffix metadata comes before the coded frame.
    EarlySuffixMetadata,
    /// A coded frame starts with a tile group that is not its first one.
    MissingFirstTileGroup,
    /// A frame OBU continues the coded frame of a show-existing-frame OBU.
    ExtraObuAfterShowExistingFrame,
    /// The OBUs of one coded frame have two types.
    MixedFrameTypes {
        /// Type of the first OBU of the coded frame.
        first: ObuType,
        /// Type of this OBU.
        found: ObuType,
    },
    /// A frame unit without output has a second buffer removal timing OBU.
    RepeatedBufferRemovalTiming,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum SegRole {
    ContentInterpretation,
    MultiFrameHeader,
    BufferRemovalTiming,
    QuantizationMatrix,
    FilmGrain,
    Metadata(Option<bool>),
    TileFrame(Option<bool>, Option<bool>),
    SefFrame,
    TipFrame(Option<bool>),
    BridgeFrame(Option<bool>),
    Padding,
}

impl SegRole {
    /// The role of an OBU without frame data.
    pub(crate) fn of_ancillary(obu: &ObuEnvelope<'_>) -> Self {
        match obu.header.obu_type {
            ObuType::ContentInterpretation => Self::ContentInterpretation,
            ObuType::MultiFrameHeader => Self::MultiFrameHeader,
            ObuType::BufferRemovalTiming => Self::BufferRemovalTiming,
            ObuType::QuantizationMatrix => Self::QuantizationMatrix,
            ObuType::FilmGrain => Self::FilmGrain,
            ObuType::MetadataShort | ObuType::MetadataGroup => Self::Metadata(first_bit(obu)),
            _ => Self::Padding,
        }
    }
    /// The role of a frame OBU. `single_picture` is the flag of the active sequence header.
    pub(crate) fn of_frame(
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
        single_picture: Option<bool>,
    ) -> Self {
        match obu.header.obu_type {
            ObuType::LeadingSef | ObuType::RegularSef => Self::SefFrame,
            ObuType::BridgeFrame => Self::BridgeFrame(single_picture),
            ObuType::LeadingTip | ObuType::RegularTip => Self::TipFrame(frame_output(core)),
            _ => Self::TileFrame(first_bit(obu), frame_output(core)),
        }
    }
    pub(crate) fn output(self) -> Option<bool> {
        match self {
            Self::SefFrame => Some(true),
            Self::TileFrame(_, o) | Self::TipFrame(o) | Self::BridgeFrame(o) => o,
            _ => None,
        }
    }
    fn is_head(self) -> bool {
        matches!(
            self,
            Self::ContentInterpretation
                | Self::MultiFrameHeader
                | Self::BufferRemovalTiming
                | Self::QuantizationMatrix
                | Self::FilmGrain
                | Self::Metadata(Some(false))
        )
    }
    fn no_delim(self) -> bool {
        matches!(self, Self::TipFrame(_) | Self::BridgeFrame(_))
    }
}

/// `metadata_is_suffix` of a metadata OBU, or `is_first_tile_group` of a tile group OBU.
fn first_bit(obu: &ObuEnvelope<'_>) -> Option<bool> {
    obu.payload.first().map(|&b| b & 0x80 != 0)
}

/// Whether the syntax shows that a frame is output, now or later.
pub(crate) fn frame_output(core: Option<&FrameHeaderCore>) -> Option<bool> {
    let core = core?;
    match (core.immediate_output_frame, core.implicit_output_frame) {
        (Some(a), Some(b)) => Some(a || b),
        (Some(true), _) | (_, Some(true)) => Some(true),
        _ => None,
    }
}

/// The relation of a frame OBU to the coded frame units of its layer (AV2 § 7.3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameBoundary {
    /// The OBU has the first data of a coded frame.
    OpensNewUnit,
    /// The OBU has more data of the current coded frame.
    ContinuesUnit,
    /// The syntax does not show whether a new coded frame starts.
    Ambiguous,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Region {
    #[default]
    Start,
    AfterCi,
    Mfh,
    PreFrame,
    CodedFrame,
    SuffixTail,
}

#[derive(Debug, Default)]
struct UnitState {
    region: Region,
    saw_ci: bool,
    saw_brt: bool,
    second_brt: Option<ByteOffset>,
    coded: Option<(ObuType, bool)>,
    head: Option<ByteOffset>,
    blind: bool,
}

#[derive(Debug, Default)]
struct XLayerUnits {
    slots: [[UnitState; 4]; 8],
    active_slots: u32,
    opened: [u32; 8],
}

#[derive(Debug, Default)]
pub(crate) struct FrameUnitSegmenter {
    layers: [Option<Box<XLayerUnits>>; 32],
    active_xlayers: XLayerSet,
}

fn note(facts: &mut Vec<StructureFact>, offset: ByteOffset, kind: StructureKind) {
    facts.push(StructureFact { offset, kind });
}

impl FrameUnitSegmenter {
    pub(crate) fn completed_units(&self, x: ExtendedLayerId, m: EmbeddedLayerId) -> u32 {
        self.layers[usize::from(x.get())]
            .as_ref()
            .map_or(0, |l| l.opened[usize::from(m.get())].saturating_sub(1))
    }

    /// Ends the open frame units of all layers at the end of a temporal unit.
    pub(crate) fn flush(&mut self, facts: &mut Vec<StructureFact>) {
        for x in core::mem::take(&mut self.active_xlayers).iter() {
            let Some(layer) = self.layers[usize::from(x.get())].as_deref_mut() else {
                continue;
            };
            layer.opened = [0; 8];
            let mut mask = core::mem::take(&mut layer.active_slots);
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let st = core::mem::take(&mut layer.slots[bit / 4][bit % 4]);
                Self::resolve(&st, facts);
                if let (Some(offset), None) = (st.head, st.coded) {
                    note(facts, offset, StructureKind::MissingCodedFrame);
                }
            }
        }
    }

    pub(crate) fn commits_pending_ref_update(&self, obu: &ObuEnvelope<'_>, role: SegRole) -> bool {
        if obu.header.extended_layer_id.is_global() || matches!(role, SegRole::Padding) {
            return false;
        }
        let Some(layer) = &self.layers[usize::from(obu.header.extended_layer_id.get())] else {
            return true;
        };
        let st = &layer.slots[usize::from(obu.header.embedded_layer_id.get())]
            [usize::from(obu.header.temporal_layer_id.get())];
        st.coded.is_none()
            || Self::starts_new(st, role, obu.header.obu_type)
            || role.no_delim()
            || matches!(role, SegRole::TileFrame(None, _))
    }

    pub(crate) fn observe(
        &mut self,
        obu: &ObuEnvelope<'_>,
        role: SegRole,
        facts: &mut Vec<StructureFact>,
    ) -> Option<FrameBoundary> {
        use StructureKind as K;
        let h = &obu.header;
        if h.extended_layer_id.is_global() || matches!(role, SegRole::Padding) {
            return None;
        }
        let (x, m, t, off) = (
            usize::from(h.extended_layer_id.get()),
            usize::from(h.embedded_layer_id.get()),
            usize::from(h.temporal_layer_id.get()),
            obu.offset,
        );
        self.active_xlayers.insert(h.extended_layer_id);
        let layer = self.layers[x].get_or_insert_default();
        layer.active_slots |= 1u32 << (m * 4 + t);
        let (st, opened) = (&mut layer.slots[m][t], &mut layer.opened[m]);
        if Self::starts_new(st, role, h.obu_type) {
            Self::resolve(st, facts);
            *st = UnitState::default();
        }
        if role.is_head() {
            st.head.get_or_insert(off);
        }
        match role {
            SegRole::ContentInterpretation => {
                if *opened > 1 || (st.coded.is_none() && *opened > 0) {
                    note(facts, off, K::ContentInterpretationAfterFirstUnit);
                }
                if !st.blind {
                    if st.saw_ci {
                        note(facts, off, K::RepeatedContentInterpretation);
                    } else if st.region != Region::Start {
                        note(facts, off, K::LateContentInterpretation);
                    }
                }
                st.saw_ci = true;
                if st.region == Region::Start {
                    st.region = Region::AfterCi;
                }
                None
            }
            SegRole::MultiFrameHeader => {
                if !st.blind {
                    if matches!(
                        st.region,
                        Region::PreFrame | Region::CodedFrame | Region::SuffixTail
                    ) {
                        note(facts, off, K::LateMultiFrameHeader);
                    }
                    st.region = Region::Mfh;
                }
                None
            }
            SegRole::BufferRemovalTiming => {
                if st.saw_brt {
                    st.second_brt.get_or_insert(off);
                }
                st.saw_brt = true;
                if !st.blind {
                    st.region = Region::PreFrame;
                }
                None
            }
            SegRole::QuantizationMatrix | SegRole::FilmGrain => {
                if !st.blind {
                    st.region = Region::PreFrame;
                }
                None
            }
            SegRole::Metadata(suf) => {
                match suf {
                    None => st.blind = true,
                    Some(false) if !st.blind => st.region = Region::PreFrame,
                    Some(true) if !st.blind => {
                        if matches!(
                            st.region,
                            Region::Start | Region::AfterCi | Region::Mfh | Region::PreFrame
                        ) {
                            note(facts, off, K::EarlySuffixMetadata);
                        } else {
                            st.region = Region::SuffixTail;
                        }
                    }
                    _ => {}
                }
                None
            }
            SegRole::TileFrame(..)
            | SegRole::SefFrame
            | SegRole::TipFrame(_)
            | SegRole::BridgeFrame(_) => Some(Self::observe_frame(st, opened, role, obu, facts)),
            SegRole::Padding => None,
        }
    }

    fn starts_new(u: &UnitState, role: SegRole, ty: ObuType) -> bool {
        match u.region {
            Region::CodedFrame => {
                role.is_head()
                    || matches!(role, SegRole::TileFrame(Some(true), _) | SegRole::SefFrame)
                    || (role.no_delim() && u.coded.is_some_and(|(ft, _)| ft != ty))
            }
            Region::SuffixTail => {
                role.is_head()
                    || matches!(
                        role,
                        SegRole::TileFrame(..)
                            | SegRole::SefFrame
                            | SegRole::TipFrame(_)
                            | SegRole::BridgeFrame(_)
                    )
            }
            _ => false,
        }
    }

    fn observe_frame(
        st: &mut UnitState,
        opened: &mut u32,
        role: SegRole,
        obu: &ObuEnvelope<'_>,
        facts: &mut Vec<StructureFact>,
    ) -> FrameBoundary {
        use StructureKind as K;
        let (ty, off) = (obu.header.obu_type, obu.offset);
        match &mut st.coded {
            None => {
                if matches!(role, SegRole::TileFrame(Some(false), _)) {
                    note(facts, off, K::MissingFirstTileGroup);
                }
                st.coded = Some((ty, role.output() == Some(false)));
                if !st.blind {
                    st.region = Region::CodedFrame;
                }
                *opened = opened.saturating_add(1);
                FrameBoundary::OpensNewUnit
            }
            Some((ft, non_out)) => {
                if matches!(role, SegRole::TileFrame(None, _)) {
                    *non_out = false;
                    FrameBoundary::Ambiguous
                } else if ft.is_sef() {
                    note(facts, off, K::ExtraObuAfterShowExistingFrame);
                    FrameBoundary::ContinuesUnit
                } else if *ft != ty {
                    note(
                        facts,
                        off,
                        K::MixedFrameTypes {
                            first: *ft,
                            found: ty,
                        },
                    );
                    FrameBoundary::ContinuesUnit
                } else if role.no_delim() {
                    if !matches!(role, SegRole::BridgeFrame(Some(_))) {
                        *non_out = false;
                    }
                    FrameBoundary::Ambiguous
                } else {
                    FrameBoundary::ContinuesUnit
                }
            }
        }
    }

    fn resolve(u: &UnitState, facts: &mut Vec<StructureFact>) {
        if let (Some((_, true)), Some(off)) = (u.coded, u.second_brt) {
            note(facts, off, StructureKind::RepeatedBufferRemovalTiming);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::{obu::ObuHeader, types::TemporalLayerId};

    fn obu(obu_type: ObuType, offset: u64) -> ObuEnvelope<'static> {
        ObuEnvelope {
            offset: ByteOffset::new(offset),
            size: 1,
            header: ObuHeader {
                has_header_extension: true,
                obu_type,
                temporal_layer_id: TemporalLayerId::from_bits(0),
                embedded_layer_id: EmbeddedLayerId::from_bits(0),
                extended_layer_id: ExtendedLayerId::from_bits(0),
                header_size_bytes: 2,
            },
            payload: &[],
        }
    }
    const BRIDGE: SegRole = SegRole::BridgeFrame(Some(false));

    #[test]
    fn same_type_adjacent_bridge_reports_ambiguous_boundary() {
        let (mut seg, mut r) = (FrameUnitSegmenter::default(), Vec::new());
        assert_eq!(
            seg.observe(&obu(ObuType::BridgeFrame, 0), BRIDGE, &mut r),
            Some(FrameBoundary::OpensNewUnit)
        );
        assert_eq!(
            seg.observe(&obu(ObuType::BridgeFrame, 1), BRIDGE, &mut r),
            Some(FrameBoundary::Ambiguous)
        );
        assert_eq!(r, []);
    }
    #[test]
    fn same_type_adjacent_bridge_keeps_type_decided_non_output_class() {
        let (mut seg, mut r) = (FrameUnitSegmenter::default(), Vec::new());
        for (i, (ty, role)) in [
            (ObuType::BufferRemovalTiming, SegRole::BufferRemovalTiming),
            (ObuType::BufferRemovalTiming, SegRole::BufferRemovalTiming),
            (ObuType::BridgeFrame, BRIDGE),
        ]
        .into_iter()
        .enumerate()
        {
            seg.observe(&obu(ty, i as u64), role, &mut r);
        }
        assert_eq!(
            seg.observe(&obu(ObuType::BridgeFrame, 3), BRIDGE, &mut r),
            Some(FrameBoundary::Ambiguous)
        );
        seg.flush(&mut r);
        assert_eq!(
            r,
            [StructureFact {
                offset: ByteOffset::new(1),
                kind: StructureKind::RepeatedBufferRemovalTiming
            }]
        );
    }
    #[test]
    fn different_type_and_commits_pending_ref_update() {
        let (mut seg, mut r) = (FrameUnitSegmenter::default(), Vec::new());
        seg.observe(&obu(ObuType::BridgeFrame, 0), BRIDGE, &mut r);
        assert_eq!(
            seg.observe(
                &obu(ObuType::RegularTip, 1),
                SegRole::TipFrame(Some(true)),
                &mut r
            ),
            Some(FrameBoundary::OpensNewUnit)
        );
        let (open, cont, unread) = (
            SegRole::TileFrame(Some(true), Some(true)),
            SegRole::TileFrame(Some(false), Some(true)),
            SegRole::TileFrame(None, Some(true)),
        );
        macro_rules! chk_ref {
            ($($p:expr => $ty:expr, $role:expr, $wb:expr, $wc:expr;)*) => {
                $(
                    let (mut p, mut a, mut rep) = (FrameUnitSegmenter::default(), FrameUnitSegmenter::default(), Vec::new());
                    let prior: Option<(ObuType, SegRole)> = $p;
                    if let Some((pty, prole)) = prior { p.observe(&obu(pty, 0), prole, &mut rep); a.observe(&obu(pty, 0), prole, &mut rep); }
                    let next = obu($ty, u64::from(prior.is_some()));
                    assert_eq!((a.observe(&next, $role, &mut rep), p.commits_pending_ref_update(&next, $role)), (Some($wb), $wc));
                )*
            };
        }
        chk_ref! {
            Some((ObuType::BridgeFrame, BRIDGE)) => ObuType::BridgeFrame, BRIDGE, FrameBoundary::Ambiguous, true;
            None => ObuType::BridgeFrame, BRIDGE, FrameBoundary::OpensNewUnit, true;
            Some((ObuType::RegularTileGroup, open)) => ObuType::RegularTileGroup, cont, FrameBoundary::ContinuesUnit, false;
            Some((ObuType::RegularTileGroup, open)) => ObuType::RegularTileGroup, unread, FrameBoundary::Ambiguous, true;
        }
    }
}
