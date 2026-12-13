// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-frame-unit segmentation (AV2 § 7.3.3 / § 7.3.4 / § 7.3.5).

use splot_core::annexb::ObuEnvelope;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType};

use crate::XLayerSet;
use crate::diagnostic::{Diagnostic, ValidationReport};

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

impl UnitState {
    fn note_head(&mut self, offset: ByteOffset) {
        self.head_offset.get_or_insert(offset);
    }
}

#[derive(Debug, Clone, Copy)]
enum FlushKind {
    TemporalUnitBoundary,
    EndOfStream,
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
        self.flush_open_units(FlushKind::TemporalUnitBoundary, report);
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
        self.flush_open_units(FlushKind::EndOfStream, report);
    }

    fn flush_open_units(&mut self, kind: FlushKind, report: &mut ValidationReport) {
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
                Self::report_head_only_unit(&state, kind, report);
            }
        }
    }

    fn report_head_only_unit(unit: &UnitState, kind: FlushKind, report: &mut ValidationReport) {
        let (Some(offset), None) = (unit.head_offset, unit.coded_frame) else {
            return;
        };
        let diagnostic = match kind {
            FlushKind::TemporalUnitBoundary => Diagnostic::error(
                "frame-unit/missing-coded-frame",
                "a coded frame unit's head OBUs (content-interpretation / multi-frame-header / pre-frame) are not followed by a coded frame before the temporal unit ends; every coded frame unit must contain exactly one coded frame"
                    .to_owned(),
            ),
            FlushKind::EndOfStream => Diagnostic::warning(
                "frame-unit/missing-coded-frame",
                "a coded frame unit's head OBUs (content-interpretation / multi-frame-header / pre-frame) are not followed by a coded frame before the end of the bitstream; every coded frame unit must contain exactly one coded frame (the stream may be truncated)"
                    .to_owned(),
            ),
        };
        report.push(
            diagnostic
                .with_spec_section("7.3.3")
                .with_byte_offset(offset),
        );
    }
    pub(crate) fn commits_pending_ref_update(&self, obu: &ObuEnvelope<'_>, role: SegRole) -> bool {
        if obu.header.extended_layer_id.is_global() || matches!(role, SegRole::Padding) {
            return false;
        }
        let x = usize::from(obu.header.extended_layer_id.get());
        let m = usize::from(obu.header.embedded_layer_id.get());
        let t = usize::from(obu.header.temporal_layer_id.get());
        let Some(layer) = &self.layers[x] else {
            return true;
        };
        let state = &layer.slots[m][t];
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
        if obu.header.extended_layer_id.is_global() {
            return None;
        }
        if matches!(role, SegRole::Padding) {
            return None;
        }
        let xlayer = obu.header.extended_layer_id;
        let x = usize::from(xlayer.get());
        let m = usize::from(obu.header.embedded_layer_id.get());
        let t = usize::from(obu.header.temporal_layer_id.get());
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
            state.note_head(obu.offset);
        }
        match role {
            SegRole::ContentInterpretation => {
                Self::observe_ci(state, *opened_count, obu, report);
                None
            }
            SegRole::MultiFrameHeader => {
                Self::observe_mfh(state, obu, report);
                None
            }
            SegRole::BufferRemovalTiming => {
                Self::observe_brt(state, obu);
                None
            }
            SegRole::QuantizationMatrix | SegRole::FilmGrain => {
                if !state.region_blind {
                    state.region = Region::PreFrame;
                }
                None
            }
            SegRole::Metadata { is_suffix } => {
                Self::observe_metadata(state, is_suffix, obu, report);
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
        let is_unit_head = is_unit_head(role);
        let starts_next_coded_frame = matches!(
            role,
            SegRole::TileFrame {
                is_first_tile_group: Some(true),
                ..
            }
        );
        let starts_next_sef = matches!(role, SegRole::SefFrame);
        let starts_next_no_delimiter_frame = is_no_delimiter_frame_role(role)
            && unit
                .coded_frame
                .is_some_and(|frame| frame.obu_type != obu_type);
        match unit.region {
            Region::CodedFrame => {
                is_unit_head
                    || starts_next_coded_frame
                    || starts_next_sef
                    || starts_next_no_delimiter_frame
            }
            Region::SuffixTail => is_unit_head || is_frame_role(role),
            _ => false,
        }
    }

    fn observe_ci(
        unit: &mut UnitState,
        opened_count: u32,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        let completed = opened_count.saturating_sub(1);
        let in_later_unit = completed > 0 || (unit.coded_frame.is_none() && opened_count > 0);
        if in_later_unit {
            report.err(
                "frame-unit/ci-not-in-first-frame-unit",
                "7.3.8.10",
                obu.offset,
                "OBU_CONTENT_INTERPRETATION appears outside the first coded frame unit of its embedded layer in the temporal unit"
                    .to_owned(),
            );
        }
        if !unit.region_blind {
            if unit.saw_ci {
                report.err(
                    "frame-unit/duplicate-content-interpretation",
                    "7.3.3",
                    obu.offset,
                    "a coded frame unit carries more than one OBU_CONTENT_INTERPRETATION (zero or one permitted)"
                        .to_owned(),
                );
            } else if !matches!(unit.region, Region::Start) {
                report.err(
                    "frame-unit/region-order",
                    "7.3.3",
                    obu.offset,
                    "OBU_CONTENT_INTERPRETATION must precede the multi-frame-header, pre-frame, and coded-frame regions of its coded frame unit"
                        .to_owned(),
                );
            }
        }
        unit.saw_ci = true;
        if matches!(unit.region, Region::Start) {
            unit.region = Region::AfterCi;
        }
    }

    fn observe_mfh(unit: &mut UnitState, obu: &ObuEnvelope<'_>, report: &mut ValidationReport) {
        if !unit.region_blind
            && matches!(
                unit.region,
                Region::PreFrame | Region::CodedFrame | Region::SuffixTail
            )
        {
            report.err(
                "frame-unit/region-order",
                "7.3.3",
                obu.offset,
                "OBU_MULTI_FRAME_HEADER must precede the pre-frame and coded-frame regions of its coded frame unit"
                    .to_owned(),
            );
        }
        if !unit.region_blind {
            unit.region = Region::Mfh;
        }
    }

    fn observe_brt(unit: &mut UnitState, obu: &ObuEnvelope<'_>) {
        if unit.saw_brt {
            unit.second_brt_offset.get_or_insert(obu.offset);
        }
        unit.saw_brt = true;
        if !unit.region_blind {
            unit.region = Region::PreFrame;
        }
    }

    fn observe_metadata(
        unit: &mut UnitState,
        is_suffix: Option<bool>,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        match is_suffix {
            None => unit.region_blind = true,
            Some(false) => {
                if !unit.region_blind {
                    unit.region = Region::PreFrame;
                }
            }
            Some(true) => {
                if !unit.region_blind {
                    if matches!(
                        unit.region,
                        Region::Start | Region::AfterCi | Region::Mfh | Region::PreFrame
                    ) {
                        report.err(
                            "frame-unit/suffix-metadata-before-coded-frame",
                            "7.3.3",
                            obu.offset,
                            "suffix metadata (metadata_is_suffix == 1) appears before the coded frame of its coded frame unit"
                                .to_owned(),
                        );
                    } else {
                        unit.region = Region::SuffixTail;
                    }
                }
            }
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
                    report.err(
                        "frame-unit/first-tile-group-flag",
                        "7.3.3",
                        obu.offset,
                        "the first tile OBU of a coded frame must have is_first_tile_group == 1"
                            .to_owned(),
                    );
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
                    report.err(
                        "frame-unit/sef-single-obu",
                        "7.3.3",
                        obu.offset,
                        "a SEF coded frame must consist of exactly one OBU; a non-SEF frame OBU follows the SEF in the same coded frame unit"
                            .to_owned(),
                    );
                    FrameBoundary::ContinuesUnit
                } else if frame.obu_type != obu_type {
                    report.err(
                        "frame-unit/mixed-coded-frame-types",
                        "7.3.3",
                        obu.offset,
                        format!(
                            "the OBUs of a coded frame must all share one obu_type; {} follows {}",
                            obu_type.spec_name(),
                            frame.obu_type.spec_name()
                        ),
                    );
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
        let Some(frame) = &unit.coded_frame else {
            return;
        };
        if frame.non_output
            && let Some(offset) = unit.second_brt_offset
        {
            report.err(
                "frame-unit/buffer-removal-timing-multiplicity",
                "7.3.4",
                offset,
                "a coded non-output frame unit carries more than one OBU_BUFFER_REMOVAL_TIMING (zero or one permitted; an output frame unit permits more)"
                    .to_owned(),
            );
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
                is_suffix: Some(false),
            }
    )
}

fn is_frame_role(role: SegRole) -> bool {
    matches!(
        role,
        SegRole::TileFrame { .. }
            | SegRole::SefFrame
            | SegRole::TipFrame { .. }
            | SegRole::BridgeFrame { .. }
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
    #[test]
    fn same_type_adjacent_bridge_reports_ambiguous_boundary() {
        let mut seg = FrameUnitSegmenter::default();
        let mut r = ValidationReport::new();
        let first = seg.observe(
            &obu(ObuType::BridgeFrame, 0),
            SegRole::BridgeFrame {
                output: Some(false),
            },
            &mut r,
        );
        let second = seg.observe(
            &obu(ObuType::BridgeFrame, 1),
            SegRole::BridgeFrame {
                output: Some(false),
            },
            &mut r,
        );
        assert_eq!(
            first,
            Some(FrameBoundary::OpensNewUnit),
            "the first bridge opens a coded frame unit"
        );
        assert_eq!(
            second,
            Some(FrameBoundary::Ambiguous),
            "a same-type no-delimiter bridge adjacency is unit-count-ambiguous, so the \
             second bridge must report Ambiguous (not ContinuesUnit)"
        );
        assert!(
            r.errors().next().is_none(),
            "the ambiguous bridge adjacency emits no structural diagnostic (same type, no \
             SEF); report: {r}"
        );
    }
    #[test]
    fn same_type_adjacent_bridge_keeps_type_decided_non_output_class() {
        let mut seg = FrameUnitSegmenter::default();
        let mut r = ValidationReport::new();
        seg.observe(
            &obu(ObuType::BufferRemovalTiming, 0),
            SegRole::BufferRemovalTiming,
            &mut r,
        );
        seg.observe(
            &obu(ObuType::BufferRemovalTiming, 1),
            SegRole::BufferRemovalTiming,
            &mut r,
        );
        seg.observe(
            &obu(ObuType::BridgeFrame, 2),
            SegRole::BridgeFrame {
                output: Some(false),
            },
            &mut r,
        );
        let second = seg.observe(
            &obu(ObuType::BridgeFrame, 3),
            SegRole::BridgeFrame {
                output: Some(false),
            },
            &mut r,
        );
        assert_eq!(second, Some(FrameBoundary::Ambiguous));
        seg.finish(&mut r);
        assert!(
            r.errors()
                .any(|d| d.rule_id == "frame-unit/buffer-removal-timing-multiplicity"),
            "the bridge unit keeps its known non-output class across the ambiguous \
             boundary, so the § 7.3.4 BRT multiplicity bound must still fire; report: {r}"
        );
    }
    #[test]
    fn different_type_adjacent_no_delimiter_frames_split_decidedly() {
        let mut seg = FrameUnitSegmenter::default();
        let mut r = ValidationReport::new();
        seg.observe(
            &obu(ObuType::BridgeFrame, 0),
            SegRole::BridgeFrame {
                output: Some(false),
            },
            &mut r,
        );
        let second = seg.observe(
            &obu(ObuType::RegularTip, 1),
            SegRole::TipFrame { output: Some(true) },
            &mut r,
        );
        assert_eq!(
            second,
            Some(FrameBoundary::OpensNewUnit),
            "a different-type no-delimiter frame is a decidable boundary, so it opens a \
             new unit (not Ambiguous)"
        );
    }
    #[test]
    fn commits_pending_ref_update_matches_observe_commit_decision() {
        fn commit_for(boundary: Option<FrameBoundary>) -> bool {
            matches!(
                boundary,
                Some(FrameBoundary::OpensNewUnit | FrameBoundary::Ambiguous)
            )
        }
        let mut peek_seg = FrameUnitSegmenter::default();
        let mut authority_seg = FrameUnitSegmenter::default();
        let mut r = ValidationReport::new();
        let bridge = SegRole::BridgeFrame {
            output: Some(false),
        };
        peek_seg.observe(&obu(ObuType::BridgeFrame, 0), bridge, &mut r);
        authority_seg.observe(&obu(ObuType::BridgeFrame, 0), bridge, &mut r);
        let second = obu(ObuType::BridgeFrame, 1);
        let peek = peek_seg.commits_pending_ref_update(&second, bridge);
        let boundary = authority_seg.observe(&second, bridge, &mut r);
        assert_eq!(boundary, Some(FrameBoundary::Ambiguous));
        assert!(
            peek,
            "a same-type no-delimiter bridge opener is an Ambiguous boundary that commits \
             the prior frame's §7.23 update; the peek must agree (codex F1)"
        );
        assert_eq!(peek, commit_for(boundary));
        let peek_seg = FrameUnitSegmenter::default();
        let mut authority_seg = FrameUnitSegmenter::default();
        let first = obu(ObuType::BridgeFrame, 0);
        let bridge = SegRole::BridgeFrame {
            output: Some(false),
        };
        let peek = peek_seg.commits_pending_ref_update(&first, bridge);
        let boundary = authority_seg.observe(&first, bridge, &mut r);
        assert_eq!(boundary, Some(FrameBoundary::OpensNewUnit));
        assert_eq!(peek, commit_for(boundary));
        assert!(peek);
        let mut peek_seg = FrameUnitSegmenter::default();
        let mut authority_seg = FrameUnitSegmenter::default();
        let open = SegRole::TileFrame {
            is_first_tile_group: Some(true),
            output: Some(true),
        };
        let cont = SegRole::TileFrame {
            is_first_tile_group: Some(false),
            output: Some(true),
        };
        peek_seg.observe(&obu(ObuType::RegularTileGroup, 0), open, &mut r);
        authority_seg.observe(&obu(ObuType::RegularTileGroup, 0), open, &mut r);
        let next = obu(ObuType::RegularTileGroup, 1);
        let peek = peek_seg.commits_pending_ref_update(&next, cont);
        let boundary = authority_seg.observe(&next, cont, &mut r);
        assert_eq!(boundary, Some(FrameBoundary::ContinuesUnit));
        assert!(
            !peek,
            "a decided same-type tile continuation does not commit the pending update"
        );
        assert_eq!(peek, commit_for(boundary));
        let mut peek_seg = FrameUnitSegmenter::default();
        let mut authority_seg = FrameUnitSegmenter::default();
        let unreadable = SegRole::TileFrame {
            is_first_tile_group: None,
            output: Some(true),
        };
        peek_seg.observe(&obu(ObuType::RegularTileGroup, 0), open, &mut r);
        authority_seg.observe(&obu(ObuType::RegularTileGroup, 0), open, &mut r);
        let next = obu(ObuType::RegularTileGroup, 1);
        let peek = peek_seg.commits_pending_ref_update(&next, unreadable);
        let boundary = authority_seg.observe(&next, unreadable, &mut r);
        assert_eq!(boundary, Some(FrameBoundary::Ambiguous));
        assert!(peek);
        assert_eq!(peek, commit_for(boundary));
    }
}
