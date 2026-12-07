// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-extended-layer-unit (CELU) and DOH constraints (AV2 § 7.3.6 / § 7.3.7).

use splot_core::annexb::ObuEnvelope;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType};

use crate::diagnostic::{Diagnostic, ValidationReport};
use crate::frame_unit::FrameBoundary;
use crate::{MLayerSet, XLayerSet};

#[derive(Debug, Clone, Copy)]
pub(crate) enum CeluRole {
    LayerConfigurationRecord,
    OperatingPointSet,
    AtlasSegment,
    SequenceHeader,
    ContentInterpretation,
    Frame(FrameFacts),
    Padding,
    FrameInterior,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameFacts {
    pub obu_type: ObuType,
    pub boundary: FrameBoundary,
    pub output: Option<bool>,
    pub order_hint: Option<u32>,
    pub order_hint_bits: Option<u32>,
    pub leadingness: Leadingness,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leadingness {
    Leading,
    Regular,
    Indeterminate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CeluPhase {
    Start,
    LayerConfigurationRecord,
    OperatingPointSet,
    AtlasSegment,
    SequenceHeader,
    Frames,
}

#[derive(Debug, Default, Clone, Copy)]
struct EmbeddedLayerState {
    units_opened: u32,
    saw_output_unit: bool,
    saw_nonoutput_unit: bool,
    output_class_unknown: bool,
    output_slot_consumed: bool,
    output_slot_grammar_reported: bool,
    output_presence_poisoned: bool,
}

#[derive(Debug)]
struct CeluState {
    phase: CeluPhase,
    first_offset: ByteOffset,
    embedded: [Option<EmbeddedLayerState>; 8],
    active_embedded: MLayerSet,
    max_embedded_seen: Option<EmbeddedLayerId>,
    saw_frame_bearing_obu: bool,
    output_order_hint: Option<(u32, Option<u32>, ByteOffset)>,
    order_hint_undecidable: bool,
    order_hint_mismatch: Option<(u32, u32, ByteOffset)>,
    leading: Option<bool>,
    leading_mismatch_reported: bool,
    saw_clk: bool,
    saw_olk: bool,
    clk_olk_mix_reported: bool,
    lowest_embedded_first_unit: Option<LowestEmbeddedFirstUnit>,
}

#[derive(Debug, Clone, Copy)]
struct LowestEmbeddedFirstUnit {
    embedded: EmbeddedLayerId,
    is_clk: bool,
    is_olk: bool,
    offset: ByteOffset,
}

impl CeluState {
    fn new(first_offset: ByteOffset) -> Self {
        Self {
            phase: CeluPhase::Start,
            first_offset,
            embedded: [const { None }; 8],
            active_embedded: MLayerSet::default(),
            max_embedded_seen: None,
            saw_frame_bearing_obu: false,
            output_order_hint: None,
            order_hint_undecidable: false,
            order_hint_mismatch: None,
            leading: None,
            leading_mismatch_reported: false,
            saw_clk: false,
            saw_olk: false,
            clk_olk_mix_reported: false,
            lowest_embedded_first_unit: None,
        }
    }

    fn embedded_mut(&mut self, id: EmbeddedLayerId) -> &mut EmbeddedLayerState {
        self.active_embedded.insert(id);
        self.embedded[usize::from(id.get())].get_or_insert_default()
    }
}

#[derive(Debug, Default)]
struct DohTuAccumulator {
    output_order_hint_by_bits: [Option<u32>; 17],
    order_hint_mismatch: Option<(u32, u32, ByteOffset)>,
    first_order_hint_bits: Option<u32>,
    bits_mismatch: Option<(u32, u32, ByteOffset)>,
}

#[derive(Debug, Default)]
pub(crate) struct CodedExtendedLayerTracker {
    celus: [Option<Box<CeluState>>; 32],
    active_xlayers: XLayerSet,
    doh: DohTuAccumulator,
    doh_flag_active: bool,
}

impl CodedExtendedLayerTracker {
    pub(crate) fn observe(
        &mut self,
        obu: &ObuEnvelope<'_>,
        role: CeluRole,
        report: &mut ValidationReport,
    ) {
        if obu.header.extended_layer_id.is_global() {
            return;
        }
        if matches!(role, CeluRole::Padding) {
            return;
        }

        let xlayer = obu.header.extended_layer_id;
        let embedded = obu.header.embedded_layer_id;
        let x = usize::from(xlayer.get());
        let is_new = self.active_xlayers.insert(xlayer);
        let celu = self.celus[x].get_or_insert_with(|| Box::new(CeluState::new(obu.offset)));
        if is_new {
            **celu = CeluState::new(obu.offset);
        }

        match role {
            CeluRole::LayerConfigurationRecord => {
                Self::advance_hls_phase(celu, CeluPhase::LayerConfigurationRecord, obu, report);
            }
            CeluRole::OperatingPointSet => {
                Self::advance_hls_phase(celu, CeluPhase::OperatingPointSet, obu, report);
            }
            CeluRole::AtlasSegment => {
                Self::advance_hls_phase(celu, CeluPhase::AtlasSegment, obu, report);
            }
            CeluRole::SequenceHeader => {
                Self::advance_hls_phase(celu, CeluPhase::SequenceHeader, obu, report);
            }
            CeluRole::ContentInterpretation => {
                celu.phase = CeluPhase::Frames;
                Self::note_embedded_layer_ordering(celu, embedded, obu, report);
                Self::observe_ci(celu, embedded, obu, report);
            }
            CeluRole::FrameInterior => {
                celu.phase = CeluPhase::Frames;
                Self::note_embedded_layer_ordering(celu, embedded, obu, report);
            }
            CeluRole::Frame(facts) => {
                celu.phase = CeluPhase::Frames;
                celu.saw_frame_bearing_obu = true;
                Self::observe_frame(celu, embedded, facts, obu, report);
            }
            CeluRole::Padding => {}
        }
    }

    fn advance_hls_phase(
        celu: &mut CeluState,
        phase: CeluPhase,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        let earlier_hls_phase = matches!(
            celu.phase,
            CeluPhase::LayerConfigurationRecord
                | CeluPhase::OperatingPointSet
                | CeluPhase::AtlasSegment
                | CeluPhase::SequenceHeader
        );
        if earlier_hls_phase && celu.phase > phase {
            report.push(celu_error(
                "celu/in-unit-order",
                obu,
                format!(
                    "{} appears after a later HLS-header phase in its coded extended layer \
                     unit; § 7.3.6 orders the HLS headers layer-configuration-record → \
                     operating-point-set → atlas-segment → sequence-header",
                    obu.header.obu_type.spec_name()
                ),
            ));
        }
        // Advance monotonically: never move the phase backward, so a later in-order header
        // of an already-passed phase (zero-or-more of each) does not reset progress.
        if phase > celu.phase {
            celu.phase = phase;
        }
    }

    fn note_embedded_layer_ordering(
        celu: &mut CeluState,
        embedded: EmbeddedLayerId,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        if let Some(prev) = celu.max_embedded_seen
            && embedded < prev
        {
            report.push(celu_error(
                "celu/in-unit-order",
                obu,
                format!(
                    "a frame unit at obu_mlayer_id {} opens after a frame unit at \
                     obu_mlayer_id {}; § 7.3.6 orders the embedded-layer frame units in \
                     ascending obu_mlayer_id",
                    embedded.get(),
                    prev.get()
                ),
            ));
        }
        if celu.max_embedded_seen.is_none_or(|prev| embedded > prev) {
            celu.max_embedded_seen = Some(embedded);
        }
    }

    fn record_clk_olk_identity(
        celu: &mut CeluState,
        obu_type: ObuType,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        if obu_type == ObuType::ClosedLoopKey {
            celu.saw_clk = true;
        }
        if obu_type == ObuType::OpenLoopKey {
            celu.saw_olk = true;
        }
        if celu.saw_clk && celu.saw_olk && !celu.clk_olk_mix_reported {
            celu.clk_olk_mix_reported = true;
            report.push(celu_error(
                "celu/clk-olk-mixed",
                obu,
                "a coded extended layer unit contains both an OBU_CLOSED_LOOP_KEY and an \
                 OBU_OPEN_LOOP_KEY; § 7.3.6 forbids mixing the two in one coded extended \
                 layer unit"
                    .to_owned(),
            ));
        }
    }

    fn record_leadingness(
        celu: &mut CeluState,
        leadingness: Leadingness,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        let leading = match leadingness {
            Leadingness::Leading => Some(true),
            Leadingness::Regular => Some(false),
            Leadingness::Indeterminate => None,
        };
        if let Some(is_leading) = leading {
            match celu.leading {
                None => celu.leading = Some(is_leading),
                Some(prev) if prev != is_leading && !celu.leading_mismatch_reported => {
                    celu.leading_mismatch_reported = true;
                    report.push(celu_error(
                        "celu/leading-frame-mix",
                        obu,
                        "a coded extended layer unit mixes leading and non-leading frame units; \
                         § 7.3.6 requires all frame units in a coded extended layer unit to be \
                         leading frames if any is a leading frame"
                            .to_owned(),
                    ));
                }
                Some(_) => {}
            }
        }
    }

    fn observe_ci(
        celu: &CeluState,
        embedded: EmbeddedLayerId,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        let units_opened = celu.embedded[usize::from(embedded.get())]
            .as_ref()
            .map_or(0, |state| state.units_opened);
        if units_opened >= 1 {
            report.push(celu_error(
                "celu/content-interpretation-not-in-first-unit",
                obu,
                "OBU_CONTENT_INTERPRETATION appears outside the first frame unit of its \
                 embedded layer in the coded extended layer unit (§ 7.3.6)"
                    .to_owned(),
            ));
        }
    }

    fn observe_frame(
        celu: &mut CeluState,
        embedded: EmbeddedLayerId,
        facts: FrameFacts,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        match facts.boundary {
            FrameBoundary::ContinuesUnit => {
                Self::note_embedded_layer_ordering(celu, embedded, obu, report);
                Self::record_clk_olk_identity(celu, facts.obu_type, obu, report);
                Self::record_leadingness(celu, facts.leadingness, obu, report);
                return;
            }
            FrameBoundary::Ambiguous => {
                Self::note_embedded_layer_ordering(celu, embedded, obu, report);
                Self::record_clk_olk_identity(celu, facts.obu_type, obu, report);
                Self::record_leadingness(celu, facts.leadingness, obu, report);
                if facts.output != Some(false) {
                    celu.embedded_mut(embedded).output_presence_poisoned = true;
                }
                return;
            }
            FrameBoundary::OpensNewUnit => {}
        }

        {
            let layer = celu.embedded_mut(embedded);
            if layer.output_slot_consumed && !layer.output_slot_grammar_reported {
                layer.output_slot_grammar_reported = true;
                report.push(celu_error(
                    "celu/in-unit-order",
                    obu,
                    format!(
                        "a coded frame unit opens in obu_mlayer_id {} after that embedded \
                         layer's coded output frame unit; § 7.3.6 requires the coded output \
                         frame unit to be the last frame unit in each embedded layer of a \
                         coded extended layer unit",
                        embedded.get()
                    ),
                ));
            }
        }

        Self::note_embedded_layer_ordering(celu, embedded, obu, report);

        let is_clk = facts.obu_type == ObuType::ClosedLoopKey;
        let is_olk = facts.obu_type == ObuType::OpenLoopKey;
        Self::record_clk_olk_identity(celu, facts.obu_type, obu, report);

        let layer = celu.embedded_mut(embedded);
        let unit_index = layer.units_opened;
        layer.units_opened = layer.units_opened.saturating_add(1);
        match facts.output {
            Some(true) => {
                layer.saw_output_unit = true;
                layer.output_slot_consumed = true;
            }
            Some(false) => layer.saw_nonoutput_unit = true,
            None => layer.output_class_unknown = true,
        }

        let is_first_unit_of_layer = unit_index == 0;
        if is_first_unit_of_layer {
            let replace = celu
                .lowest_embedded_first_unit
                .is_none_or(|cur| embedded < cur.embedded);
            if replace {
                celu.lowest_embedded_first_unit = Some(LowestEmbeddedFirstUnit {
                    embedded,
                    is_clk,
                    is_olk,
                    offset: obu.offset,
                });
            }
        }

        if (is_clk || is_olk) && !is_first_unit_of_layer {
            let key = if is_clk {
                "OBU_CLOSED_LOOP_KEY"
            } else {
                "OBU_OPEN_LOOP_KEY"
            };
            report.push(celu_error(
                "celu/key-not-in-first-unit",
                obu,
                format!(
                    "{key} opens a frame unit that is not the first coded frame unit of its \
                     embedded layer in the coded extended layer unit; § 7.3.6 permits CLK / \
                     OLK OBUs only in each embedded layer's first frame unit"
                ),
            ));
        }

        Self::record_leadingness(celu, facts.leadingness, obu, report);

        if facts.output == Some(true) {
            match facts.order_hint {
                Some(order_hint) => match celu.output_order_hint {
                    None => {
                        celu.output_order_hint =
                            Some((order_hint, facts.order_hint_bits, obu.offset));
                    }
                    Some((first, _, _)) => {
                        if first != order_hint && celu.order_hint_mismatch.is_none() {
                            celu.order_hint_mismatch = Some((first, order_hint, obu.offset));
                        }
                    }
                },
                None => celu.order_hint_undecidable = true,
            }
        }
    }

    fn resolve_celu(celu: &CeluState, doh: &mut DohTuAccumulator, report: &mut ValidationReport) {
        let mut has_decided_unit = false;
        let mut all_without_output = true;
        for embedded in celu.active_embedded.iter() {
            let Some(l) = celu.embedded[usize::from(embedded.get())].as_ref() else {
                continue;
            };
            if l.saw_output_unit || l.saw_nonoutput_unit {
                has_decided_unit = true;
            }
            if l.saw_output_unit || l.output_class_unknown || l.output_presence_poisoned {
                all_without_output = false;
            }
        }
        let header_only = !celu.saw_frame_bearing_obu;
        let frame_bearing_without_output = has_decided_unit && all_without_output;
        if header_only || frame_bearing_without_output {
            report.err(
                "celu/missing-output-frame-unit",
                "7.3.6",
                celu.first_offset,
                "a coded extended layer unit contains no coded output frame unit; § 7.3.6 \
                     requires at least one coded output frame unit per coded extended layer unit"
                    .to_owned(),
            );
        }

        for embedded in celu.active_embedded.iter() {
            let Some(layer) = celu.embedded[usize::from(embedded.get())].as_ref() else {
                continue;
            };
            if layer.saw_nonoutput_unit
                && !layer.saw_output_unit
                && !layer.output_class_unknown
                && !layer.output_presence_poisoned
            {
                report.err(
                    "celu/non-output-without-output",
                    "7.3.6",
                    celu.first_offset,
                    format!(
                        "embedded layer {} of a coded extended layer unit has a coded \
                             non-output frame unit but no coded output frame unit; § 7.3.6 \
                             requires a coded output frame unit in each embedded layer that \
                             has a coded non-output frame unit",
                        embedded.get()
                    ),
                );
            }
        }

        if let Some(lowest) = celu.lowest_embedded_first_unit
            && !(celu.saw_clk && celu.saw_olk)
        {
            if celu.saw_clk && !lowest.is_clk {
                report.err(
                    "celu/lowest-layer-not-key",
                    "7.3.6",
                    lowest.offset,
                    "a coded extended layer unit contains an OBU_CLOSED_LOOP_KEY, but the \
                         lowest embedded layer's first coded frame unit is not a CLK; § 7.3.6 \
                         requires it to be a CLK"
                        .to_owned(),
                );
            }
            if celu.saw_olk && !lowest.is_olk {
                report.err(
                    "celu/lowest-layer-not-key",
                    "7.3.6",
                    lowest.offset,
                    "a coded extended layer unit contains an OBU_OPEN_LOOP_KEY, but the \
                         lowest embedded layer's first coded frame unit is not an OLK; § 7.3.6 \
                         requires it to be an OLK"
                        .to_owned(),
                );
            }
        }

        if let Some((first, found, offset)) = celu.order_hint_mismatch {
            report.err(
                "celu/output-order-hint-mismatch",
                "7.3.6",
                offset,
                format!(
                    "coded output frame units in one coded extended layer unit carry \
                         different OrderHint values ({first} and {found}); § 7.3.6 requires \
                         all coded output frame units in a coded extended layer unit to share \
                         one OrderHint"
                ),
            );
        }

        if !celu.order_hint_undecidable
            && let Some((order_hint, order_hint_bits, offset)) = celu.output_order_hint
        {
            doh.note_celu_output_order_hint(order_hint, order_hint_bits, offset);
        }
    }

    pub(crate) fn note_order_hint_bits(
        &mut self,
        order_hint_bits: Option<u32>,
        offset: ByteOffset,
    ) {
        if let Some(bits) = order_hint_bits {
            self.doh.note_order_hint_bits(bits, offset);
        }
    }

    pub(crate) fn set_doh_flag_active(&mut self, active: bool) {
        self.doh_flag_active = active;
    }

    pub(crate) fn reset_temporal_unit(&mut self, report: &mut ValidationReport) {
        for xlayer in self.active_xlayers.iter() {
            if let Some(celu) = self.celus[usize::from(xlayer.get())].as_deref() {
                Self::resolve_celu(celu, &mut self.doh, report);
            }
        }
        if self.doh_flag_active {
            self.doh.resolve(report);
        }
        self.active_xlayers.clear();
        self.doh = DohTuAccumulator::default();
        self.doh_flag_active = false;
    }

    pub(crate) fn finish(&mut self, report: &mut ValidationReport) {
        self.reset_temporal_unit(report);
    }
}

impl DohTuAccumulator {
    fn note_celu_output_order_hint(
        &mut self,
        order_hint: u32,
        order_hint_bits: Option<u32>,
        offset: ByteOffset,
    ) {
        let Some(bits) = order_hint_bits else {
            return;
        };
        let Some(slot) = usize::try_from(bits)
            .ok()
            .and_then(|idx| self.output_order_hint_by_bits.get_mut(idx))
        else {
            return;
        };
        match *slot {
            None => *slot = Some(order_hint),
            Some(representative) => {
                if representative != order_hint && self.order_hint_mismatch.is_none() {
                    self.order_hint_mismatch = Some((representative, order_hint, offset));
                }
            }
        }
    }

    fn note_order_hint_bits(&mut self, bits: u32, offset: ByteOffset) {
        match self.first_order_hint_bits {
            None => self.first_order_hint_bits = Some(bits),
            Some(first) => {
                if first != bits && self.bits_mismatch.is_none() {
                    self.bits_mismatch = Some((first, bits, offset));
                }
            }
        }
    }

    fn resolve(&self, report: &mut ValidationReport) {
        if let Some((first, found, offset)) = self.bits_mismatch {
            report.err(
                "celu/doh-order-hint-bits-mismatch",
                "7.3.7",
                offset,
                format!(
                    "frame units in one temporal unit carry different OrderHintBits \
                         ({first} and {found}) while a DOH constraint flag is set; § 7.3.7 \
                         requires all frame units in a temporal unit to share one OrderHintBits"
                ),
            );
        }
        if let Some((first, found, offset)) = self.order_hint_mismatch {
            report.err(
                "celu/doh-order-hint-mismatch",
                "7.3.7",
                offset,
                format!(
                    "coded output frame units in different coded extended layer units of \
                         one temporal unit carry different OrderHint values ({first} and \
                         {found}) while a DOH constraint flag is set; § 7.3.7 / § 7.4.6 \
                         require them to share one OrderHint"
                ),
            );
        }
    }
}

fn celu_error(rule_id: &'static str, obu: &ObuEnvelope<'_>, message: String) -> Diagnostic {
    Diagnostic::error(rule_id, message)
        .with_spec_section("7.3.6")
        .with_byte_offset(obu.offset)
}

#[cfg(test)]
mod tests;
