// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-frame-unit segmentation (AV2 § 7.3.3 / § 7.3.4 / § 7.3.5).

use splot_core::annexb::ObuEnvelope;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType};

use crate::XLayerSet;
use crate::diagnostic::{ValidationReport, emit_err, emit_warn};

#[derive(Debug, Clone, Copy)]
pub(crate) enum SegRole {
    ContentInterpretation,
    MultiFrameHeader,
    BufferRemovalTiming,
    QuantizationMatrix,
    FilmGrain,
    Metadata {
        is_suffix: Option<bool>,
    },
    TileFrame {
        is_first_tile_group: Option<bool>,
        output: Option<bool>,
    },
    SefFrame,
    TipFrame {
        output: Option<bool>,
    },
    BridgeFrame {
        output: Option<bool>,
    },
    Padding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameBoundary {
    OpensNewUnit,
    ContinuesUnit,
    Ambiguous,
}

#[derive(Debug, Clone, Copy)]
struct CodedFrameState {
    obu_type: ObuType,
    non_output: bool,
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
    second_brt_offset: Option<ByteOffset>,
    coded_frame: Option<CodedFrameState>,
    head_offset: Option<ByteOffset>,
    region_blind: bool,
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
    pub(crate) fn reset_temporal_unit(&mut self, report: &mut ValidationReport) {
        self.flush_open_units(false, report);
    }

    pub(crate) fn completed_units_for_embedded_layer(
        &self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
    ) -> u32 {
        self.layers[usize::from(xlayer.get())]
            .as_ref()
            .map_or(0, |layer| {
                layer.opened[usize::from(mlayer.get())].saturating_sub(1)
            })
    }

    pub(crate) fn finish(&mut self, report: &mut ValidationReport) {
        self.flush_open_units(true, report);
    }

    fn flush_open_units(&mut self, end_of_stream: bool, report: &mut ValidationReport) {
        for xlayer in core::mem::take(&mut self.active_xlayers).iter() {
            let Some(layer) = self.layers[usize::from(xlayer.get())].as_deref_mut() else {
                continue;
            };
            layer.opened = [0; 8];
            let mut mask = core::mem::take(&mut layer.active_slots);
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let state = core::mem::take(&mut layer.slots[bit / 4][bit % 4]);
                Self::resolve_unit(&state, report);
                if let (Some(off), None) = (state.head_offset, state.coded_frame) {
                    if end_of_stream {
                        emit_warn!(report, off, "frame-unit/missing-coded-frame", "7.3.3"; "a coded frame unit's head OBUs (content-interpretation / multi-frame-header / pre-frame) are not followed by a coded frame before the end of the bitstream; every coded frame unit must contain exactly one coded frame (the stream may be truncated)");
                    } else {
                        emit_err!(report, off, "frame-unit/missing-coded-frame", "7.3.3"; "a coded frame unit's head OBUs (content-interpretation / multi-frame-header / pre-frame) are not followed by a coded frame before the temporal unit ends; every coded frame unit must contain exactly one coded frame");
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
        let state = &layer.slots[usize::from(obu.header.embedded_layer_id.get())]
            [usize::from(obu.header.temporal_layer_id.get())];
        state.coded_frame.is_none()
            || Self::starts_new_unit(state, role, obu.header.obu_type)
            || is_no_delimiter_frame_role(role)
            || matches!(
                role,
                SegRole::TileFrame {
                    is_first_tile_group: None,
                    ..
                }
            )
    }

    pub(crate) fn observe(
        &mut self,
        obu: &ObuEnvelope<'_>,
        role: SegRole,
        report: &mut ValidationReport,
    ) -> Option<FrameBoundary> {
        if obu.header.extended_layer_id.is_global() || matches!(role, SegRole::Padding) {
            return None;
        }
        let xlayer = obu.header.extended_layer_id;
        let (x, m, t) = (
            usize::from(xlayer.get()),
            usize::from(obu.header.embedded_layer_id.get()),
            usize::from(obu.header.temporal_layer_id.get()),
        );
        self.active_xlayers.insert(xlayer);
        let layer = self.layers[x].get_or_insert_default();
        layer.active_slots |= 1u32 << (m * 4 + t);
        let state = &mut layer.slots[m][t];
        let opened_count = &mut layer.opened[m];
        if Self::starts_new_unit(state, role, obu.header.obu_type) {
            Self::resolve_unit(state, report);
            *state = UnitState::default();
        }
        if is_unit_head(role) {
            state.head_offset.get_or_insert(obu.offset);
        }
        match role {
            SegRole::ContentInterpretation => {
                Self::observe_ci(state, *opened_count, obu, report);
                None
            }
            SegRole::MultiFrameHeader => {
                if !state.region_blind {
                    if matches!(
                        state.region,
                        Region::PreFrame | Region::CodedFrame | Region::SuffixTail
                    ) {
                        emit_err!(report, obu.offset, "frame-unit/region-order", "7.3.3"; "OBU_MULTI_FRAME_HEADER must precede the pre-frame and coded-frame regions of its coded frame unit");
                    }
                    state.region = Region::Mfh;
                }
                None
            }
            SegRole::BufferRemovalTiming => {
                if state.saw_brt {
                    state.second_brt_offset.get_or_insert(obu.offset);
                }
                state.saw_brt = true;
                if !state.region_blind {
                    state.region = Region::PreFrame;
                }
                None
            }
            SegRole::QuantizationMatrix | SegRole::FilmGrain => {
                if !state.region_blind {
                    state.region = Region::PreFrame;
                }
                None
            }
            SegRole::Metadata { is_suffix } => {
                match is_suffix {
                    None => state.region_blind = true,
                    Some(false) if !state.region_blind => state.region = Region::PreFrame,
                    Some(true) if !state.region_blind => {
                        if matches!(
                            state.region,
                            Region::Start | Region::AfterCi | Region::Mfh | Region::PreFrame
                        ) {
                            emit_err!(report, obu.offset, "frame-unit/suffix-metadata-before-coded-frame", "7.3.3"; "suffix metadata (metadata_is_suffix == 1) appears before the coded frame of its coded frame unit");
                        } else {
                            state.region = Region::SuffixTail;
                        }
                    }
                    _ => {}
                }
                None
            }
            SegRole::TileFrame { .. }
            | SegRole::SefFrame
            | SegRole::TipFrame { .. }
            | SegRole::BridgeFrame { .. } => {
                Some(Self::observe_frame(state, opened_count, role, obu, report))
            }
            SegRole::Padding => None,
        }
    }

    fn starts_new_unit(unit: &UnitState, role: SegRole, obu_type: ObuType) -> bool {
        match unit.region {
            Region::CodedFrame => {
                is_unit_head(role)
                    || matches!(
                        role,
                        SegRole::TileFrame {
                            is_first_tile_group: Some(true),
                            ..
                        } | SegRole::SefFrame
                    )
                    || (is_no_delimiter_frame_role(role)
                        && unit.coded_frame.is_some_and(|f| f.obu_type != obu_type))
            }
            Region::SuffixTail => {
                is_unit_head(role)
                    || matches!(
                        role,
                        SegRole::TileFrame { .. }
                            | SegRole::SefFrame
                            | SegRole::TipFrame { .. }
                            | SegRole::BridgeFrame { .. }
                    )
            }
            _ => false,
        }
    }

    fn observe_ci(
        unit: &mut UnitState,
        opened_count: u32,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        if opened_count > 1 || (unit.coded_frame.is_none() && opened_count > 0) {
            emit_err!(report, obu.offset, "frame-unit/ci-not-in-first-frame-unit", "7.3.8.10"; "OBU_CONTENT_INTERPRETATION appears outside the first coded frame unit of its embedded layer in the temporal unit");
        }
        if !unit.region_blind {
            if unit.saw_ci {
                emit_err!(report, obu.offset, "frame-unit/duplicate-content-interpretation", "7.3.3"; "a coded frame unit carries more than one OBU_CONTENT_INTERPRETATION (zero or one permitted)");
            } else if !matches!(unit.region, Region::Start) {
                emit_err!(report, obu.offset, "frame-unit/region-order", "7.3.3"; "OBU_CONTENT_INTERPRETATION must precede the multi-frame-header, pre-frame, and coded-frame regions of its coded frame unit");
            }
        }
        unit.saw_ci = true;
        if matches!(unit.region, Region::Start) {
            unit.region = Region::AfterCi;
        }
    }

    fn observe_frame(
        state: &mut UnitState,
        opened_count: &mut u32,
        role: SegRole,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) -> FrameBoundary {
        let obu_type = obu.header.obu_type;
        match &mut state.coded_frame {
            None => {
                if matches!(
                    role,
                    SegRole::TileFrame {
                        is_first_tile_group: Some(false),
                        ..
                    }
                ) {
                    emit_err!(report, obu.offset, "frame-unit/first-tile-group-flag", "7.3.3"; "the first tile OBU of a coded frame must have is_first_tile_group == 1");
                }
                state.coded_frame = Some(CodedFrameState {
                    obu_type,
                    non_output: role.output() == Some(false),
                });
                if !state.region_blind {
                    state.region = Region::CodedFrame;
                }
                *opened_count = opened_count.saturating_add(1);
                FrameBoundary::OpensNewUnit
            }
            Some(frame) => {
                if matches!(
                    role,
                    SegRole::TileFrame {
                        is_first_tile_group: None,
                        ..
                    }
                ) {
                    frame.non_output = false;
                    FrameBoundary::Ambiguous
                } else if frame.obu_type.is_sef() {
                    emit_err!(report, obu.offset, "frame-unit/sef-single-obu", "7.3.3"; "a SEF coded frame must consist of exactly one OBU; a non-SEF frame OBU follows the SEF in the same coded frame unit");
                    FrameBoundary::ContinuesUnit
                } else if frame.obu_type != obu_type {
                    emit_err!(report, obu.offset, "frame-unit/mixed-coded-frame-types", "7.3.3"; "the OBUs of a coded frame must all share one obu_type; {} follows {}", obu_type.spec_name(), frame.obu_type.spec_name());
                    FrameBoundary::ContinuesUnit
                } else if is_no_delimiter_frame_role(role) {
                    if !matches!(role, SegRole::BridgeFrame { output: Some(_) }) {
                        frame.non_output = false;
                    }
                    FrameBoundary::Ambiguous
                } else {
                    FrameBoundary::ContinuesUnit
                }
            }
        }
    }

    fn resolve_unit(unit: &UnitState, report: &mut ValidationReport) {
        if let (Some(frame), Some(off)) = (&unit.coded_frame, unit.second_brt_offset)
            && frame.non_output
        {
            emit_err!(report, off, "frame-unit/buffer-removal-timing-multiplicity", "7.3.4"; "a coded non-output frame unit carries more than one OBU_BUFFER_REMOVAL_TIMING (zero or one permitted; an output frame unit permits more)");
        }
    }
}

fn is_unit_head(role: SegRole) -> bool {
    matches!(
        role,
        SegRole::ContentInterpretation
            | SegRole::MultiFrameHeader
            | SegRole::BufferRemovalTiming
            | SegRole::QuantizationMatrix
            | SegRole::FilmGrain
            | SegRole::Metadata {
                is_suffix: Some(false)
            }
    )
}

fn is_no_delimiter_frame_role(role: SegRole) -> bool {
    matches!(role, SegRole::TipFrame { .. } | SegRole::BridgeFrame { .. })
}

impl SegRole {
    pub(crate) fn output(self) -> Option<bool> {
        match self {
            Self::SefFrame => Some(true),
            Self::TileFrame { output, .. }
            | Self::TipFrame { output }
            | Self::BridgeFrame { output } => output,
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::obu::ObuHeader;
    use splot_core::types::TemporalLayerId;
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
    const BRIDGE: SegRole = SegRole::BridgeFrame {
        output: Some(false),
    };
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
    fn different_type_adjacent_no_delimiter_frames_split_decidedly() {
        let (mut seg, mut r) = (FrameUnitSegmenter::default(), ValidationReport::new());
        seg.observe(&obu(ObuType::BridgeFrame, 0), BRIDGE, &mut r);
        let tip = SegRole::TipFrame { output: Some(true) };
        assert_eq!(
            seg.observe(&obu(ObuType::RegularTip, 1), tip, &mut r),
            Some(FrameBoundary::OpensNewUnit)
        );
    }
    #[test]
    fn commits_pending_ref_update_matches_observe_commit_decision() {
        type Case = (
            Option<(ObuType, SegRole)>,
            ObuType,
            SegRole,
            FrameBoundary,
            bool,
        );
        let open = SegRole::TileFrame {
            is_first_tile_group: Some(true),
            output: Some(true),
        };
        let cont = SegRole::TileFrame {
            is_first_tile_group: Some(false),
            output: Some(true),
        };
        let unread = SegRole::TileFrame {
            is_first_tile_group: None,
            output: Some(true),
        };
        let cases: &[Case] = &[
            (
                Some((ObuType::BridgeFrame, BRIDGE)),
                ObuType::BridgeFrame,
                BRIDGE,
                FrameBoundary::Ambiguous,
                true,
            ),
            (
                None,
                ObuType::BridgeFrame,
                BRIDGE,
                FrameBoundary::OpensNewUnit,
                true,
            ),
            (
                Some((ObuType::RegularTileGroup, open)),
                ObuType::RegularTileGroup,
                cont,
                FrameBoundary::ContinuesUnit,
                false,
            ),
            (
                Some((ObuType::RegularTileGroup, open)),
                ObuType::RegularTileGroup,
                unread,
                FrameBoundary::Ambiguous,
                true,
            ),
        ];
        for &(prior, ty, role, want_b, want_commit) in cases {
            let (mut peek_seg, mut auth_seg, mut r) = (
                FrameUnitSegmenter::default(),
                FrameUnitSegmenter::default(),
                ValidationReport::new(),
            );
            if let Some((pty, prole)) = prior {
                peek_seg.observe(&obu(pty, 0), prole, &mut r);
                auth_seg.observe(&obu(pty, 0), prole, &mut r);
            }
            let next = obu(ty, u64::from(prior.is_some()));
            let peek = peek_seg.commits_pending_ref_update(&next, role);
            let b = auth_seg.observe(&next, role, &mut r);
            assert_eq!(b, Some(want_b));
            assert_eq!(peek, want_commit);
        }
    }
}
