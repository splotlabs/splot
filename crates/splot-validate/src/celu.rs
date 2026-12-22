// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-extended-layer-unit (CELU) and DOH constraints (AV2 § 7.3.6 / § 7.3.7).

use splot_core::annexb::ObuEnvelope;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType};

use crate::diagnostic::{ValidationReport, check_err, emit_err};
use crate::{MLayerSet, XLayerSet};
use splot_parser::FrameBoundary;

#[derive(Debug, Clone, Copy)]
pub(crate) enum CeluRole {
    LayerConfigurationRecord,
    OperatingPointSet,
    AtlasSegment,
    SequenceHeader,
    ContentInterpretation,
    Frame(CeluFrame),
    Padding,
    FrameInterior,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CeluFrame {
    pub boundary: FrameBoundary,
    pub output: Option<bool>,
    pub order_hint: Option<u32>,
    pub order_hint_bits: Option<u32>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CeluPhase {
    #[default]
    Start,
    Lcr,
    Ops,
    Atlas,
    Seq,
    Frames,
}

#[derive(Debug, Default, Clone, Copy)]
struct EmbState {
    opened: u32,
    saw_out: bool,
    saw_non: bool,
    unk: bool,
    slot_rep: bool,
}

/// The first two values that differ, with the offset of the second one.
#[derive(Debug, Clone, Copy)]
struct Mismatch {
    first: u32,
    found: u32,
    offset: ByteOffset,
}

#[derive(Debug, Clone, Copy)]
struct OutputOrderHint {
    value: u32,
    bits: Option<u32>,
    offset: ByteOffset,
}

/// The first frame unit of the lowest embedded layer.
#[derive(Debug, Clone, Copy)]
struct LowestFrameUnit {
    mlayer: EmbeddedLayerId,
    is_clk: bool,
    is_olk: bool,
    offset: ByteOffset,
}

#[derive(Debug, Default)]
struct CeluState {
    phase: CeluPhase,
    first_off: ByteOffset,
    emb: [Option<EmbState>; 8],
    active_m: MLayerSet,
    max_m: Option<EmbeddedLayerId>,
    saw_frame: bool,
    out_oh: Option<OutputOrderHint>,
    oh_unk: bool,
    oh_mis: Option<Mismatch>,
    leading: Option<bool>,
    lead_rep: bool,
    saw_clk: bool,
    saw_olk: bool,
    mix_rep: bool,
    lowest_first: Option<LowestFrameUnit>,
}

impl CeluState {
    fn emb_mut(&mut self, id: EmbeddedLayerId) -> &mut EmbState {
        self.active_m.insert(id);
        self.emb[usize::from(id.get())].get_or_insert_default()
    }
}

#[derive(Debug, Default)]
struct DohTu {
    oh_by_bits: [Option<u32>; 17],
    oh_mis: Option<Mismatch>,
    first_bits: Option<u32>,
    bits_mis: Option<Mismatch>,
}

#[derive(Debug, Default)]
pub(crate) struct CodedExtendedLayerTracker {
    celus: [Option<Box<CeluState>>; 32],
    active_x: XLayerSet,
    doh: DohTu,
    doh_active: bool,
}

impl CodedExtendedLayerTracker {
    pub(crate) fn observe(
        &mut self,
        obu: &ObuEnvelope<'_>,
        role: CeluRole,
        rep: &mut ValidationReport,
    ) {
        let (x, m, off) = (
            obu.header.extended_layer_id,
            obu.header.embedded_layer_id,
            obu.offset,
        );
        if x.is_global() || matches!(role, CeluRole::Padding) {
            return;
        }
        let is_new = self.active_x.insert(x);
        let celu = self.celus[usize::from(x.get())].get_or_insert_default();
        if is_new {
            **celu = CeluState {
                first_off: off,
                ..CeluState::default()
            };
        }
        let hls = match role {
            CeluRole::LayerConfigurationRecord => Some(CeluPhase::Lcr),
            CeluRole::OperatingPointSet => Some(CeluPhase::Ops),
            CeluRole::AtlasSegment => Some(CeluPhase::Atlas),
            CeluRole::SequenceHeader => Some(CeluPhase::Seq),
            _ => None,
        };
        if let Some(p) = hls {
            check_err!(celu.phase > p && celu.phase < CeluPhase::Frames => rep, off, "celu/in-unit-order", "7.3.6"; "{} appears after a later HLS-header phase in its coded extended layer unit; § 7.3.6 orders the HLS headers layer-configuration-record → operating-point-set → atlas-segment → sequence-header", obu.header.obu_type.spec_name());
            celu.phase = celu.phase.max(p);
            return;
        }
        celu.phase = CeluPhase::Frames;
        match role {
            CeluRole::ContentInterpretation => {
                Self::note_m_order(celu, m, off, rep);
                check_err!(celu.emb[usize::from(m.get())].is_some_and(|s| s.opened >= 1) => rep, off, "celu/content-interpretation-not-in-first-unit", "7.3.6"; "OBU_CONTENT_INTERPRETATION appears outside the first frame unit of its embedded layer in the coded extended layer unit (§ 7.3.6)");
            }
            CeluRole::FrameInterior => Self::note_m_order(celu, m, off, rep),
            CeluRole::Frame(f) => {
                celu.saw_frame = true;
                Self::observe_frame(celu, m, f, obu, rep);
            }
            _ => {}
        }
    }

    fn note_m_order(
        c: &mut CeluState,
        m: EmbeddedLayerId,
        off: ByteOffset,
        rep: &mut ValidationReport,
    ) {
        if let Some(prev) = c.max_m {
            check_err!(m < prev => rep, off, "celu/in-unit-order", "7.3.6"; "a frame unit at obu_mlayer_id {} opens after a frame unit at obu_mlayer_id {}; § 7.3.6 orders the embedded-layer frame units in ascending obu_mlayer_id", m.get(), prev.get());
        }
        if c.max_m.is_none_or(|p| m > p) {
            c.max_m = Some(m);
        }
    }

    fn record_flags(c: &mut CeluState, ty: ObuType, off: ByteOffset, rep: &mut ValidationReport) {
        c.saw_clk |= ty == ObuType::ClosedLoopKey;
        c.saw_olk |= ty == ObuType::OpenLoopKey;
        if c.saw_clk && c.saw_olk && !c.mix_rep {
            c.mix_rep = true;
            emit_err!(rep, off, "celu/clk-olk-mixed", "7.3.6"; "a coded extended layer unit contains both an OBU_CLOSED_LOOP_KEY and an OBU_OPEN_LOOP_KEY; § 7.3.6 forbids mixing the two in one coded extended layer unit");
        }
        let lead = ty.is_leading_frame();
        if lead || ty.is_regular_frame() {
            if let Some(p) = c.leading {
                if p != lead && !c.lead_rep {
                    c.lead_rep = true;
                    emit_err!(rep, off, "celu/leading-frame-mix", "7.3.6"; "a coded extended layer unit mixes leading and non-leading frame units; § 7.3.6 requires all frame units in a coded extended layer unit to be leading frames if any is a leading frame");
                }
            } else {
                c.leading = Some(lead);
            }
        }
    }

    fn observe_frame(
        c: &mut CeluState,
        m: EmbeddedLayerId,
        f: CeluFrame,
        obu: &ObuEnvelope<'_>,
        rep: &mut ValidationReport,
    ) {
        let (ty, off) = (obu.header.obu_type, obu.offset);
        if f.boundary != FrameBoundary::OpensNewUnit {
            Self::note_m_order(c, m, off, rep);
            Self::record_flags(c, ty, off, rep);
            if f.boundary == FrameBoundary::Ambiguous && f.output != Some(false) {
                c.emb_mut(m).unk = true;
            }
            return;
        }
        let layer = c.emb_mut(m);
        if layer.saw_out && !layer.slot_rep {
            layer.slot_rep = true;
            emit_err!(rep, off, "celu/in-unit-order", "7.3.6"; "a coded frame unit opens in obu_mlayer_id {} after that embedded layer's coded output frame unit; § 7.3.6 requires the coded output frame unit to be the last frame unit in each embedded layer of a coded extended layer unit", m.get());
        }
        Self::note_m_order(c, m, off, rep);
        Self::record_flags(c, ty, off, rep);
        let (is_clk, is_olk) = (ty == ObuType::ClosedLoopKey, ty == ObuType::OpenLoopKey);
        let layer = c.emb_mut(m);
        let is_first = layer.opened == 0;
        layer.opened = layer.opened.saturating_add(1);
        match f.output {
            Some(true) => layer.saw_out = true,
            Some(false) => layer.saw_non = true,
            None => layer.unk = true,
        }
        if is_first && c.lowest_first.is_none_or(|cur| m < cur.mlayer) {
            c.lowest_first = Some(LowestFrameUnit {
                mlayer: m,
                is_clk,
                is_olk,
                offset: off,
            });
        }
        check_err!((is_clk || is_olk) && !is_first => rep, off, "celu/key-not-in-first-unit", "7.3.6"; "{} opens a frame unit that is not the first coded frame unit of its embedded layer in the coded extended layer unit; § 7.3.6 permits CLK / OLK OBUs only in each embedded layer's first frame unit", if is_clk { "OBU_CLOSED_LOOP_KEY" } else { "OBU_OPEN_LOOP_KEY" });
        if f.output == Some(true) {
            match f.order_hint {
                Some(oh) => match c.out_oh {
                    None => {
                        c.out_oh = Some(OutputOrderHint {
                            value: oh,
                            bits: f.order_hint_bits,
                            offset: off,
                        });
                    }
                    Some(first) if first.value != oh && c.oh_mis.is_none() => {
                        c.oh_mis = Some(Mismatch {
                            first: first.value,
                            found: oh,
                            offset: off,
                        });
                    }
                    Some(_) => {}
                },
                None => c.oh_unk = true,
            }
        }
    }

    fn resolve(c: &CeluState, doh: &mut DohTu, rep: &mut ValidationReport) {
        let (mut decided, mut no_out, mut bad_m) = (false, true, MLayerSet::default());
        for m in c.active_m.iter() {
            if let Some(l) = c.emb[usize::from(m.get())] {
                decided |= l.saw_out || l.saw_non;
                no_out &= !(l.saw_out || l.unk);
                if l.saw_non && !l.saw_out && !l.unk {
                    bad_m.insert(m);
                }
            }
        }
        check_err!(!c.saw_frame || (decided && no_out) => rep, c.first_off, "celu/missing-output-frame-unit", "7.3.6"; "a coded extended layer unit contains no coded output frame unit; § 7.3.6 requires at least one coded output frame unit per coded extended layer unit");
        for m in bad_m.iter() {
            emit_err!(rep, c.first_off, "celu/non-output-without-output", "7.3.6"; "embedded layer {} of a coded extended layer unit has a coded non-output frame unit but no coded output frame unit; § 7.3.6 requires a coded output frame unit in each embedded layer that has a coded non-output frame unit", m.get());
        }
        if let Some(unit) = c.lowest_first
            && !(c.saw_clk && c.saw_olk)
        {
            for (saw, is_key, name, short) in [
                (c.saw_clk, unit.is_clk, "OBU_CLOSED_LOOP_KEY", "a CLK"),
                (c.saw_olk, unit.is_olk, "OBU_OPEN_LOOP_KEY", "an OLK"),
            ] {
                check_err!(saw && !is_key => rep, unit.offset, "celu/lowest-layer-not-key", "7.3.6"; "a coded extended layer unit contains an {name}, but the lowest embedded layer's first coded frame unit is not {short}; § 7.3.6 requires it to be {short}");
            }
        }
        if let Some(mis) = c.oh_mis {
            emit_err!(rep, mis.offset, "celu/output-order-hint-mismatch", "7.3.6"; "coded output frame units in one coded extended layer unit carry different OrderHint values ({} and {}); § 7.3.6 requires all coded output frame units in a coded extended layer unit to share one OrderHint", mis.first, mis.found);
        }
        if !c.oh_unk
            && let Some(hint) = c.out_oh
            && let Some(bits) = hint.bits
            && let Some(slot) = usize::try_from(bits)
                .ok()
                .and_then(|i| doh.oh_by_bits.get_mut(i))
        {
            record_mismatch(slot, &mut doh.oh_mis, hint.value, hint.offset);
        }
    }

    pub(crate) fn note_order_hint_bits(&mut self, bits: Option<u32>, off: ByteOffset) {
        if let Some(b) = bits {
            record_mismatch(&mut self.doh.first_bits, &mut self.doh.bits_mis, b, off);
        }
    }
    pub(crate) fn set_doh_flag_active(&mut self, active: bool) {
        self.doh_active = active;
    }
    pub(crate) fn reset_temporal_unit(&mut self, rep: &mut ValidationReport) {
        for x in self.active_x.iter() {
            if let Some(c) = self.celus[usize::from(x.get())].as_deref() {
                Self::resolve(c, &mut self.doh, rep);
            }
        }
        if self.doh_active {
            if let Some(mis) = self.doh.bits_mis {
                emit_err!(rep, mis.offset, "celu/doh-order-hint-bits-mismatch", "7.3.7"; "frame units in one temporal unit carry different OrderHintBits ({} and {}) while a DOH constraint flag is set; § 7.3.7 requires all frame units in a temporal unit to share one OrderHintBits", mis.first, mis.found);
            }
            if let Some(mis) = self.doh.oh_mis {
                emit_err!(rep, mis.offset, "celu/doh-order-hint-mismatch", "7.3.7"; "coded output frame units in different coded extended layer units of one temporal unit carry different OrderHint values ({} and {}) while a DOH constraint flag is set; § 7.3.7 / § 7.4.6 require them to share one OrderHint", mis.first, mis.found);
            }
        }
        self.active_x.clear();
        self.doh = DohTu::default();
        self.doh_active = false;
    }
}

fn record_mismatch(first: &mut Option<u32>, mis: &mut Option<Mismatch>, val: u32, off: ByteOffset) {
    match *first {
        None => *first = Some(val),
        Some(prev) if prev != val && mis.is_none() => {
            *mis = Some(Mismatch {
                first: prev,
                found: val,
                offset: off,
            });
        }
        Some(_) => {}
    }
}

#[cfg(test)]
mod tests;
