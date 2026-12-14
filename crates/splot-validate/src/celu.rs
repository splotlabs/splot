// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-extended-layer-unit (CELU) and DOH constraints (AV2 § 7.3.6 / § 7.3.7).

use splot_core::annexb::ObuEnvelope;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType};

use crate::diagnostic::{ValidationReport, emit_err};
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
    pub boundary: FrameBoundary,
    pub output: Option<bool>,
    pub order_hint: Option<u32>,
    pub order_hint_bits: Option<u32>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CeluPhase {
    #[default]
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
    output_slot_grammar_reported: bool,
}

#[derive(Debug, Default)]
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
    lowest_embedded_first_unit: Option<(EmbeddedLayerId, bool, bool, ByteOffset)>,
}

impl CeluState {
    fn new(first_offset: ByteOffset) -> Self {
        Self {
            first_offset,
            ..Self::default()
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
        if obu.header.extended_layer_id.is_global() || matches!(role, CeluRole::Padding) {
            return;
        }
        let (xlayer, embedded) = (obu.header.extended_layer_id, obu.header.embedded_layer_id);
        let is_new = self.active_xlayers.insert(xlayer);
        let celu = self.celus[usize::from(xlayer.get())]
            .get_or_insert_with(|| Box::new(CeluState::new(obu.offset)));
        if is_new {
            **celu = CeluState::new(obu.offset);
        }
        let hls_phase = match role {
            CeluRole::LayerConfigurationRecord => Some(CeluPhase::LayerConfigurationRecord),
            CeluRole::OperatingPointSet => Some(CeluPhase::OperatingPointSet),
            CeluRole::AtlasSegment => Some(CeluPhase::AtlasSegment),
            CeluRole::SequenceHeader => Some(CeluPhase::SequenceHeader),
            _ => None,
        };
        if let Some(phase) = hls_phase {
            if celu.phase > phase && celu.phase < CeluPhase::Frames {
                emit_err!(report, obu.offset, "celu/in-unit-order", "7.3.6"; "{} appears after a later HLS-header phase in its coded extended layer unit; § 7.3.6 orders the HLS headers layer-configuration-record → operating-point-set → atlas-segment → sequence-header", obu.header.obu_type.spec_name());
            }
            if phase > celu.phase {
                celu.phase = phase;
            }
            return;
        }
        celu.phase = CeluPhase::Frames;
        match role {
            CeluRole::ContentInterpretation => {
                Self::note_embedded_layer_ordering(celu, embedded, obu, report);
                if celu.embedded[usize::from(embedded.get())].is_some_and(|s| s.units_opened >= 1) {
                    emit_err!(report, obu.offset, "celu/content-interpretation-not-in-first-unit", "7.3.6"; "OBU_CONTENT_INTERPRETATION appears outside the first frame unit of its embedded layer in the coded extended layer unit (§ 7.3.6)");
                }
            }
            CeluRole::FrameInterior => {
                Self::note_embedded_layer_ordering(celu, embedded, obu, report);
            }
            CeluRole::Frame(facts) => {
                celu.saw_frame_bearing_obu = true;
                Self::observe_frame(celu, embedded, facts, obu, report);
            }
            _ => {}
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
            emit_err!(report, obu.offset, "celu/in-unit-order", "7.3.6"; "a frame unit at obu_mlayer_id {} opens after a frame unit at obu_mlayer_id {}; § 7.3.6 orders the embedded-layer frame units in ascending obu_mlayer_id", embedded.get(), prev.get());
        }
        if celu.max_embedded_seen.is_none_or(|prev| embedded > prev) {
            celu.max_embedded_seen = Some(embedded);
        }
    }

    fn record_frame_flags(
        celu: &mut CeluState,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        let ty = obu.header.obu_type;
        celu.saw_clk |= ty == ObuType::ClosedLoopKey;
        celu.saw_olk |= ty == ObuType::OpenLoopKey;
        if celu.saw_clk && celu.saw_olk && !celu.clk_olk_mix_reported {
            celu.clk_olk_mix_reported = true;
            emit_err!(report, obu.offset, "celu/clk-olk-mixed", "7.3.6"; "a coded extended layer unit contains both an OBU_CLOSED_LOOP_KEY and an OBU_OPEN_LOOP_KEY; § 7.3.6 forbids mixing the two in one coded extended layer unit");
        }
        let is_leading = ty.is_leading_frame();
        if is_leading || ty.is_regular_frame() {
            match celu.leading {
                None => celu.leading = Some(is_leading),
                Some(prev) if prev != is_leading && !celu.leading_mismatch_reported => {
                    celu.leading_mismatch_reported = true;
                    emit_err!(report, obu.offset, "celu/leading-frame-mix", "7.3.6"; "a coded extended layer unit mixes leading and non-leading frame units; § 7.3.6 requires all frame units in a coded extended layer unit to be leading frames if any is a leading frame");
                }
                Some(_) => {}
            }
        }
    }

    fn observe_frame(
        celu: &mut CeluState,
        embedded: EmbeddedLayerId,
        facts: FrameFacts,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        if facts.boundary != FrameBoundary::OpensNewUnit {
            Self::note_embedded_layer_ordering(celu, embedded, obu, report);
            Self::record_frame_flags(celu, obu, report);
            if facts.boundary == FrameBoundary::Ambiguous && facts.output != Some(false) {
                celu.embedded_mut(embedded).output_class_unknown = true;
            }
            return;
        }
        {
            let layer = celu.embedded_mut(embedded);
            if layer.saw_output_unit && !layer.output_slot_grammar_reported {
                layer.output_slot_grammar_reported = true;
                emit_err!(report, obu.offset, "celu/in-unit-order", "7.3.6"; "a coded frame unit opens in obu_mlayer_id {} after that embedded layer's coded output frame unit; § 7.3.6 requires the coded output frame unit to be the last frame unit in each embedded layer of a coded extended layer unit", embedded.get());
            }
        }
        Self::note_embedded_layer_ordering(celu, embedded, obu, report);
        let is_clk = obu.header.obu_type == ObuType::ClosedLoopKey;
        let is_olk = obu.header.obu_type == ObuType::OpenLoopKey;
        Self::record_frame_flags(celu, obu, report);
        let layer = celu.embedded_mut(embedded);
        let is_first = layer.units_opened == 0;
        layer.units_opened = layer.units_opened.saturating_add(1);
        match facts.output {
            Some(true) => layer.saw_output_unit = true,
            Some(false) => layer.saw_nonoutput_unit = true,
            None => layer.output_class_unknown = true,
        }
        if is_first
            && celu
                .lowest_embedded_first_unit
                .is_none_or(|c| embedded < c.0)
        {
            celu.lowest_embedded_first_unit = Some((embedded, is_clk, is_olk, obu.offset));
        }
        if (is_clk || is_olk) && !is_first {
            let key = if is_clk {
                "OBU_CLOSED_LOOP_KEY"
            } else {
                "OBU_OPEN_LOOP_KEY"
            };
            emit_err!(report, obu.offset, "celu/key-not-in-first-unit", "7.3.6"; "{key} opens a frame unit that is not the first coded frame unit of its embedded layer in the coded extended layer unit; § 7.3.6 permits CLK / OLK OBUs only in each embedded layer's first frame unit");
        }
        if facts.output == Some(true) {
            match facts.order_hint {
                Some(oh) => match celu.output_order_hint {
                    None => celu.output_order_hint = Some((oh, facts.order_hint_bits, obu.offset)),
                    Some((first, _, _)) if first != oh && celu.order_hint_mismatch.is_none() => {
                        celu.order_hint_mismatch = Some((first, oh, obu.offset));
                    }
                    Some(_) => {}
                },
                None => celu.order_hint_undecidable = true,
            }
        }
    }

    fn resolve_celu(celu: &CeluState, doh: &mut DohTuAccumulator, report: &mut ValidationReport) {
        let mut has_decided = false;
        let mut all_without_output = true;
        for embedded in celu.active_embedded.iter() {
            let Some(l) = celu.embedded[usize::from(embedded.get())].as_ref() else {
                continue;
            };
            has_decided |= l.saw_output_unit || l.saw_nonoutput_unit;
            if l.saw_output_unit || l.output_class_unknown {
                all_without_output = false;
            }
        }
        if !celu.saw_frame_bearing_obu || (has_decided && all_without_output) {
            emit_err!(report, celu.first_offset, "celu/missing-output-frame-unit", "7.3.6"; "a coded extended layer unit contains no coded output frame unit; § 7.3.6 requires at least one coded output frame unit per coded extended layer unit");
        }
        for embedded in celu.active_embedded.iter() {
            let Some(l) = celu.embedded[usize::from(embedded.get())].as_ref() else {
                continue;
            };
            if l.saw_nonoutput_unit && !l.saw_output_unit && !l.output_class_unknown {
                emit_err!(report, celu.first_offset, "celu/non-output-without-output", "7.3.6"; "embedded layer {} of a coded extended layer unit has a coded non-output frame unit but no coded output frame unit; § 7.3.6 requires a coded output frame unit in each embedded layer that has a coded non-output frame unit", embedded.get());
            }
        }
        if let Some((_, is_clk, is_olk, off)) = celu.lowest_embedded_first_unit
            && !(celu.saw_clk && celu.saw_olk)
        {
            for (saw, is_key, obu_name, short) in [
                (celu.saw_clk, is_clk, "OBU_CLOSED_LOOP_KEY", "a CLK"),
                (celu.saw_olk, is_olk, "OBU_OPEN_LOOP_KEY", "an OLK"),
            ] {
                if saw && !is_key {
                    emit_err!(report, off, "celu/lowest-layer-not-key", "7.3.6"; "a coded extended layer unit contains an {obu_name}, but the lowest embedded layer's first coded frame unit is not {short}; § 7.3.6 requires it to be {short}");
                }
            }
        }
        if let Some((first, found, offset)) = celu.order_hint_mismatch {
            emit_err!(report, offset, "celu/output-order-hint-mismatch", "7.3.6"; "coded output frame units in one coded extended layer unit carry different OrderHint values ({first} and {found}); § 7.3.6 requires all coded output frame units in a coded extended layer unit to share one OrderHint");
        }
        if !celu.order_hint_undecidable
            && let Some((oh, Some(bits), offset)) = celu.output_order_hint
            && let Some(slot) = usize::try_from(bits)
                .ok()
                .and_then(|idx| doh.output_order_hint_by_bits.get_mut(idx))
        {
            record_first_or_mismatch(slot, &mut doh.order_hint_mismatch, oh, offset);
        }
    }

    pub(crate) fn note_order_hint_bits(&mut self, bits: Option<u32>, offset: ByteOffset) {
        if let Some(bits) = bits {
            record_first_or_mismatch(
                &mut self.doh.first_order_hint_bits,
                &mut self.doh.bits_mismatch,
                bits,
                offset,
            );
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
            if let Some((first, found, offset)) = self.doh.bits_mismatch {
                emit_err!(report, offset, "celu/doh-order-hint-bits-mismatch", "7.3.7"; "frame units in one temporal unit carry different OrderHintBits ({first} and {found}) while a DOH constraint flag is set; § 7.3.7 requires all frame units in a temporal unit to share one OrderHintBits");
            }
            if let Some((first, found, offset)) = self.doh.order_hint_mismatch {
                emit_err!(report, offset, "celu/doh-order-hint-mismatch", "7.3.7"; "coded output frame units in different coded extended layer units of one temporal unit carry different OrderHint values ({first} and {found}) while a DOH constraint flag is set; § 7.3.7 / § 7.4.6 require them to share one OrderHint");
            }
        }
        self.active_xlayers.clear();
        self.doh = DohTuAccumulator::default();
        self.doh_flag_active = false;
    }
}

fn record_first_or_mismatch(
    first: &mut Option<u32>,
    mismatch: &mut Option<(u32, u32, ByteOffset)>,
    value: u32,
    offset: ByteOffset,
) {
    match *first {
        None => *first = Some(value),
        Some(prev) if prev != value && mismatch.is_none() => {
            *mismatch = Some((prev, value, offset));
        }
        Some(_) => {}
    }
}

#[cfg(test)]
mod tests;
