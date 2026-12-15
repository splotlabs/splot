// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-frame-unit segmentation (AV2 § 7.3.3 / § 7.3.4 / § 7.3.5).

use splot_core::annexb::ObuEnvelope;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType};

use crate::XLayerSet;
use crate::diagnostic::{ValidationReport, check_err, emit_err, emit_warn};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameBoundary {
    OpensNewUnit,
    ContinuesUnit,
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

impl FrameUnitSegmenter {
    pub(crate) fn reset_temporal_unit(&mut self, rep: &mut ValidationReport) {
        self.flush(false, rep);
    }
    pub(crate) fn finish(&mut self, rep: &mut ValidationReport) {
        self.flush(true, rep);
    }
    pub(crate) fn completed_units_for_embedded_layer(
        &self,
        x: ExtendedLayerId,
        m: EmbeddedLayerId,
    ) -> u32 {
        self.layers[usize::from(x.get())]
            .as_ref()
            .map_or(0, |l| l.opened[usize::from(m.get())].saturating_sub(1))
    }

    fn flush(&mut self, eos: bool, rep: &mut ValidationReport) {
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
                Self::resolve(&st, rep);
                if let (Some(off), None) = (st.head, st.coded) {
                    if eos {
                        emit_warn!(rep, off, "frame-unit/missing-coded-frame", "7.3.3"; "a coded frame unit's head OBUs (content-interpretation / multi-frame-header / pre-frame) are not followed by a coded frame before the end of the bitstream; every coded frame unit must contain exactly one coded frame (the stream may be truncated)");
                    } else {
                        emit_err!(rep, off, "frame-unit/missing-coded-frame", "7.3.3"; "a coded frame unit's head OBUs (content-interpretation / multi-frame-header / pre-frame) are not followed by a coded frame before the temporal unit ends; every coded frame unit must contain exactly one coded frame");
                    }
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
        rep: &mut ValidationReport,
    ) -> Option<FrameBoundary> {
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
            Self::resolve(st, rep);
            *st = UnitState::default();
        }
        if role.is_head() {
            st.head.get_or_insert(off);
        }
        match role {
            SegRole::ContentInterpretation => {
                check_err!(*opened > 1 || (st.coded.is_none() && *opened > 0) => rep, off, "frame-unit/ci-not-in-first-frame-unit", "7.3.8.10"; "OBU_CONTENT_INTERPRETATION appears outside the first coded frame unit of its embedded layer in the temporal unit");
                if !st.blind {
                    if st.saw_ci {
                        emit_err!(rep, off, "frame-unit/duplicate-content-interpretation", "7.3.3"; "a coded frame unit carries more than one OBU_CONTENT_INTERPRETATION (zero or one permitted)");
                    } else if st.region != Region::Start {
                        emit_err!(rep, off, "frame-unit/region-order", "7.3.3"; "OBU_CONTENT_INTERPRETATION must precede the multi-frame-header, pre-frame, and coded-frame regions of its coded frame unit");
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
                    check_err!(matches!(st.region, Region::PreFrame | Region::CodedFrame | Region::SuffixTail) => rep, off, "frame-unit/region-order", "7.3.3"; "OBU_MULTI_FRAME_HEADER must precede the pre-frame and coded-frame regions of its coded frame unit");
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
                            emit_err!(rep, off, "frame-unit/suffix-metadata-before-coded-frame", "7.3.3"; "suffix metadata (metadata_is_suffix == 1) appears before the coded frame of its coded frame unit");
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
            | SegRole::BridgeFrame(_) => Some(Self::observe_frame(st, opened, role, obu, rep)),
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
        rep: &mut ValidationReport,
    ) -> FrameBoundary {
        let (ty, off) = (obu.header.obu_type, obu.offset);
        match &mut st.coded {
            None => {
                check_err!(matches!(role, SegRole::TileFrame(Some(false), _)) => rep, off, "frame-unit/first-tile-group-flag", "7.3.3"; "the first tile OBU of a coded frame must have is_first_tile_group == 1");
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
                    emit_err!(rep, off, "frame-unit/sef-single-obu", "7.3.3"; "a SEF coded frame must consist of exactly one OBU; a non-SEF frame OBU follows the SEF in the same coded frame unit");
                    FrameBoundary::ContinuesUnit
                } else if *ft != ty {
                    emit_err!(rep, off, "frame-unit/mixed-coded-frame-types", "7.3.3"; "the OBUs of a coded frame must all share one obu_type; {} follows {}", ty.spec_name(), ft.spec_name());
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

    fn resolve(u: &UnitState, rep: &mut ValidationReport) {
        if let (Some((_, true)), Some(off)) = (u.coded, u.second_brt) {
            emit_err!(rep, off, "frame-unit/buffer-removal-timing-multiplicity", "7.3.4"; "a coded non-output frame unit carries more than one OBU_BUFFER_REMOVAL_TIMING (zero or one permitted; an output frame unit permits more)");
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
        let (mut seg, mut r) = (FrameUnitSegmenter::default(), ValidationReport::new());
        assert_eq!(
            seg.observe(&obu(ObuType::BridgeFrame, 0), BRIDGE, &mut r),
            Some(FrameBoundary::OpensNewUnit)
        );
        assert_eq!(
            seg.observe(&obu(ObuType::BridgeFrame, 1), BRIDGE, &mut r),
            Some(FrameBoundary::Ambiguous)
        );
        assert!(r.errors().next().is_none(), "{r}");
    }
    #[test]
    fn same_type_adjacent_bridge_keeps_type_decided_non_output_class() {
        let (mut seg, mut r) = (FrameUnitSegmenter::default(), ValidationReport::new());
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
        seg.finish(&mut r);
        assert!(
            r.errors()
                .any(|d| d.rule_id == "frame-unit/buffer-removal-timing-multiplicity"),
            "{r}"
        );
    }
    #[test]
    fn different_type_and_commits_pending_ref_update() {
        let (mut seg, mut r) = (FrameUnitSegmenter::default(), ValidationReport::new());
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
                    let (mut p, mut a, mut rep) = (FrameUnitSegmenter::default(), FrameUnitSegmenter::default(), ValidationReport::new());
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
