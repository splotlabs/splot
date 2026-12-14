// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Sequence header, Annex A, and HLS availability checks.

use crate::checks::{ParsedObuPayload, run_obu_checks};
use crate::options::{ExternalHlsError, ExternalHlsObjects, ExternalSequenceHeader};
use splot_core::annexb::AnnexBObuCursor;
use splot_core::hls_state::ancillary::MfhSlotTable;

use super::*;

#[derive(Debug, Default)]
pub(super) struct DistinctMlayerTracker {
    pub(super) per_xlayer: [Option<DistinctMlayerState>; 32],
    pub(super) per_xlayer_tu: [MLayerSet; 32],
    pub(super) tu_xlayers: XLayerSet,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DistinctMlayerState {
    pub(super) seen: MLayerSet,
    pub(super) first_tu: Option<u64>,
    pub(super) reported: bool,
}

impl DistinctMlayerTracker {
    pub(super) fn reset_cvs(&mut self, xlayer: ExtendedLayerId, tu_index: u64) {
        let idx = usize::from(xlayer.get());
        let tu_seen = self.per_xlayer_tu[idx];
        if tu_seen.is_empty() {
            self.per_xlayer[idx] = None;
            return;
        }
        let prior = self.per_xlayer[idx];
        let reported = prior.is_some_and(|s| s.reported && s.first_tu == Some(tu_index));
        self.per_xlayer[idx] = Some(DistinctMlayerState {
            seen: tu_seen,
            first_tu: Some(tu_index),
            reported,
        });
    }
    pub(super) fn advance_temporal_unit(&mut self) {
        for x in self.tu_xlayers.iter() {
            self.per_xlayer_tu[usize::from(x.get())] = MLayerSet::default();
        }
        self.tu_xlayers.clear();
    }
    pub(super) fn observe(
        &mut self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
        tu_index: u64,
    ) -> Option<(usize, u64)> {
        let idx = usize::from(xlayer.get());
        self.tu_xlayers.insert(xlayer);
        self.per_xlayer_tu[idx].insert(mlayer);
        let state = self.per_xlayer[idx].get_or_insert_default();
        if state.reported {
            return None;
        }
        let first_tu = *state.first_tu.get_or_insert(tu_index);
        state
            .seen
            .insert(mlayer)
            .then_some((state.seen.len(), first_tu))
    }
    pub(super) fn mark_reported(&mut self, xlayer: ExtendedLayerId) {
        self.per_xlayer[usize::from(xlayer.get())]
            .get_or_insert_default()
            .reported = true;
    }
    pub(super) fn current_count(&self, xlayer: ExtendedLayerId) -> Option<(usize, u64)> {
        let s = self.per_xlayer[usize::from(xlayer.get())].as_ref()?;
        (!s.reported && !s.seen.is_empty()).then_some((s.seen.len(), s.first_tu?))
    }
}

impl ValidatorContext {
    pub(super) fn active_general_for(
        &self,
        xlayer: ExtendedLayerId,
    ) -> Option<(SequenceHeaderId, SequenceHeaderGeneral)> {
        let id = self.active_sequence_by_xlayer[usize::from(xlayer.get())]?;
        Some((id, self.hls.sequence_header(xlayer, id)?.general))
    }
    pub(super) fn frame_confirmed_xlayers_in_current_cmvs(&self) -> XLayerSet {
        let Some(cmvs_start) = self.cmvs.current_cmvs_start_tu_index() else {
            return XLayerSet::default();
        };
        let mut result = XLayerSet::default();
        for x in self.frame_confirmed_xlayers.iter() {
            if self.frame_confirmed_activation_tu[usize::from(x.get())]
                .is_some_and(|tu| tu >= cmvs_start)
            {
                result.insert(x);
            }
        }
        result
    }
    pub(super) fn agreement_activation_for(
        &self,
        xlayer: ExtendedLayerId,
    ) -> Option<(SequenceHeaderId, SequenceHeaderGeneral)> {
        let resolved = self.active_general_for(xlayer)?;
        (self.frame_confirmed_xlayers.contains(xlayer)
            || self
                .hls
                .layer(xlayer)
                .is_some_and(|l| l.sequences.iter().flatten().count() == 1))
        .then_some(resolved)
    }
    pub(super) fn frame_confirmed_activation_for(
        &self,
        xlayer: ExtendedLayerId,
    ) -> Option<(SequenceHeaderId, SequenceHeaderGeneral)> {
        if self.frame_confirmed_xlayers.contains(xlayer) {
            self.active_general_for(xlayer)
        } else {
            None
        }
    }
    pub(super) fn on_sequence_activation(
        &mut self,
        xlayer: ExtendedLayerId,
        activation_offset: ByteOffset,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        self.check_annex_a_value_space(xlayer, report);
        self.check_activated_lcr_against_sequence(xlayer, options, report);
        if external_declares_sequence_header(options) {
            return;
        }
        if let Some((id, general)) = self.agreement_activation_for(xlayer) {
            for record in self
                .ops
                .records_for(xlayer)
                .chain(self.ops.records_for(GLOBAL_XLAYER_ID))
            {
                for entry in &record.explicit_entries {
                    if entry.xlayer_id == xlayer {
                        Self::check_ops_entry(
                            &mut self.dep_emitted,
                            record.offset.unwrap_or(activation_offset),
                            record.ops_id,
                            entry,
                            id,
                            &general,
                            report,
                        );
                    }
                }
            }
        }
        self.check_substream_max_ceilings(xlayer, options, report);
        self.note_annex_a_iop_activation(xlayer, activation_offset, options);
    }
    pub(super) fn observe_sequence_header(
        &mut self,
        obu: &ObuEnvelope<'_>,
        sequence_header: SequenceHeader,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if !sequence_header_can_activate(obu) {
            return;
        }
        let new_general = sequence_header.general;
        let seq_header_id = new_general.seq_header_id;
        let xlayer = obu.header.extended_layer_id;
        self.rap_replay.note_resend(
            RapHlsKey::SequenceHeader(xlayer, u32::from(seq_header_id.get())),
            xlayer,
        );
        self.check_seq_lcr_reference(obu, new_general.seq_lcr_id.get(), options, report);
        self.note_seq_lcr_rap_reference(obu, new_general.seq_lcr_id.get());
        let fp = payload_fingerprint(obu.payload);
        let tu = self.cvs.tu_index;
        match self.sequence_fingerprints.entry((xlayer, seq_header_id)) {
            Entry::Vacant(slot) => {
                slot.insert((fp, tu));
            }
            Entry::Occupied(mut slot) => {
                let (stored_fp, stored_tu) = *slot.get();
                if stored_fp != fp {
                    let diag = diag_err!(obu.offset, "hls/repeated-sequence-header-not-identical", "7.3.6"; "activated sequence header seq_header_id {} for obu_xlayer_id {} is repeated with different payload bytes", seq_header_id.get(), xlayer.get());
                    self.cvs.defer_or_emit(xlayer, stored_tu, diag, report);
                }
                slot.insert((fp, tu));
            }
        }
        let slot = &mut self.hls.layer_mut(xlayer).sequences[usize::from(seq_header_id.get())];
        let prev_general = if let Some(existing) = slot.as_deref_mut() {
            let old = existing.header.general;
            existing.header = sequence_header;
            existing.offset = Some(obu.offset);
            existing.fingerprint = fp;
            Some(old)
        } else {
            *slot = Some(Box::new(StoredSequenceHeader {
                header: sequence_header,
                offset: Some(obu.offset),
                fingerprint: fp,
            }));
            None
        };
        let x_idx = usize::from(xlayer.get());
        self.active_sequence_by_xlayer[x_idx].get_or_insert(seq_header_id);
        self.snapshot_lcr_association(xlayer, seq_header_id, new_general.seq_lcr_id.get());
        if prev_general.is_some_and(|old| {
            old.mlayer_dependency_map != new_general.mlayer_dependency_map
                || old.tlayer_dependency_map != new_general.tlayer_dependency_map
                || old.seq_lcr_id != new_general.seq_lcr_id
        }) {
            self.dep_emitted
                .remove(&(u64::from(xlayer.get()) | (u64::from(seq_header_id.get()) << 8)));
        }
        if self.active_sequence_by_xlayer[x_idx] == Some(seq_header_id) {
            self.on_sequence_activation(xlayer, obu.offset, options, report);
            self.check_monotonic_output_order_agreement(xlayer, obu.offset, options, report);
            if !external_declares_sequence_header(options) {
                self.retroactive_distinct_mlayer_check(
                    xlayer,
                    obu.offset.saturating_add(1),
                    report,
                );
            }
        }
    }
    pub(super) fn validate_active_sequence_limits(
        &self,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if !requires_active_sequence(obu) || external_declares_sequence_header(options) {
            return;
        }
        let xlayer = obu.header.extended_layer_id;
        let x_idx = usize::from(xlayer.get());
        let Some(seq_id) = self.active_sequence_by_xlayer[x_idx] else {
            emit_err!(report, obu.offset, "sequence-state/no-active-sequence-header", "7.3.8"; "{} uses obu_xlayer_id {} before an active sequence header is available", obu.header.obu_type.spec_name(), xlayer.get());
            return;
        };
        let Some(seq) = self.hls.sequence_header(xlayer, seq_id) else {
            emit_err!(report, obu.offset, "sequence-state/unknown-sequence-header-id", "7.3.8"; "active seq_header_id {} for obu_xlayer_id {} is unavailable", seq_id.get(), xlayer.get());
            return;
        };
        let (max_t, max_m) = self.frame_confirmed_activated_limits[x_idx]
            .unwrap_or((seq.general.max_tlayer_id, seq.general.max_mlayer_id));
        if obu.header.temporal_layer_id > max_t {
            report.err_bit(
                "sequence-state/tlayer-exceeds-max",
                "6.2.2",
                obu.offset,
                BitOffset::from_bits(6),
                format_args!(
                    "obu_tlayer_id {} exceeds active sequence max_tlayer_id {}",
                    obu.header.temporal_layer_id.get(),
                    max_t.get()
                ),
            );
        }
        if obu.header.embedded_layer_id > max_m {
            report.err_bit(
                "sequence-state/mlayer-exceeds-max",
                "6.2.2",
                obu.offset.saturating_add(1),
                BitOffset::from_bits(0),
                format_args!(
                    "obu_mlayer_id {} exceeds active sequence max_mlayer_id {}",
                    obu.header.embedded_layer_id.get(),
                    max_m.get()
                ),
            );
        }
    }
    pub(super) fn count_distinct_mlayer(
        &mut self,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let xlayer = obu.header.extended_layer_id;
        if xlayer.is_global() || external_declares_sequence_header(options) {
            return;
        }
        if let Some((count, first_tu)) =
            self.distinct_mlayer
                .observe(xlayer, obu.header.embedded_layer_id, self.cvs.tu_index)
        {
            self.emit_distinct_mlayer_exceedance(
                xlayer,
                count,
                first_tu,
                obu.offset.saturating_add(1),
                report,
            );
        }
    }
    pub(super) fn retroactive_distinct_mlayer_check(
        &mut self,
        xlayer: ExtendedLayerId,
        byte_offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        if let Some((count, first_tu)) = self.distinct_mlayer.current_count(xlayer) {
            self.emit_distinct_mlayer_exceedance(xlayer, count, first_tu, byte_offset, report);
        }
    }
    fn emit_distinct_mlayer_exceedance(
        &mut self,
        xlayer: ExtendedLayerId,
        count: usize,
        first_tu: u64,
        byte_offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        let Some((seq_id, general)) = self.active_general_for(xlayer) else {
            return;
        };
        let max = usize::from(general.seq_max_mlayer_count.get());
        if count <= max {
            return;
        }
        let diag = Diagnostic::err_bit(
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
            "6.4.1",
            byte_offset,
            BitOffset::from_bits(0),
            format_args!(
                "the coded video sequence for obu_xlayer_id {} carries {count} distinct obu_mlayer_id values, exceeding SeqMaxMlayerCnt {max} of the active sequence header {}",
                xlayer.get(),
                seq_id.get()
            ),
        );
        self.cvs.defer_or_emit(xlayer, first_tu, diag, report);
        self.distinct_mlayer.mark_reported(xlayer);
    }
}

pub(super) const HIGH_TIER_MIN_LEVEL_IDX: u8 = 4;

pub(super) fn annex_a_value_space_fingerprint(g: &SequenceHeaderGeneral) -> u64 {
    u64::from_le_bytes([
        g.seq_profile_idc.get(),
        g.chroma_format_idc.get(),
        g.bit_depth_idc.get(),
        u8::from(matches!(g.seq_tier, Tier::High)),
        g.seq_level_idx.get(),
        0,
        0,
        0,
    ])
}

pub(super) fn check_ops_level_tier_value_space(
    obu: &ObuEnvelope<'_>,
    ops: &OperatingPointSet,
    report: &mut ValidationReport,
) {
    // TODO(spec: AV2-A-LEVELS-TIERS): also check each ops_level_idx against the Annex A.4 limits.
    let (off, ops_id) = (obu.offset, ops.ops_id);
    for payload in &ops.payloads {
        let pi = payload.index;
        for entry in &payload.xlayer_entries {
            let Some(ptl) = entry.ptl_info.as_ref() else {
                continue;
            };
            let x = entry.xlayer_id.get();
            if ptl.seq_profile_idc.is_reserved() {
                emit_err!(report, off, "annex-a/profile-reserved", "A.2"; "ops_seq_profile_idc {} for extended layer {x} in OPS {ops_id} operating point {pi} is reserved (5..=30); it conforms to no AV2 profile defined in this version of the specification", ptl.seq_profile_idc.get());
            }
            if is_reserved_level(ptl.level_idx) {
                emit_err!(report, off, "annex-a/level-reserved", "A.4"; "ops_level_idx {} for extended layer {x} in OPS {ops_id} operating point {pi} is reserved (22..=30); it maps to no AV2 level defined in this version of the specification", ptl.level_idx);
            }
            if ptl.tier_flag && ptl.level_idx < HIGH_TIER_MIN_LEVEL_IDX {
                emit_warn!(report, off, "annex-a/high-tier-below-4-0", "A.4"; "ops_tier_flag is High (1) with ops_level_idx {} below level 4.0 (LevelIdx 4) for extended layer {x} in OPS {ops_id} operating point {pi}; the Table A.9 NOTE states High tier can only be signaled for level 4.0 and above (advisory: the source is an informative NOTE)", ptl.level_idx);
            }
        }
    }
}

impl ValidatorContext {
    pub(super) fn check_annex_a_value_space(
        &mut self,
        xlayer: ExtendedLayerId,
        report: &mut ValidationReport,
    ) {
        let Some((seq_id, general)) = self.frame_confirmed_activation_for(xlayer) else {
            return;
        };
        let Some(offset) = self.hls.sequence(xlayer, seq_id).and_then(|s| s.offset) else {
            return;
        };
        let key = (
            "annex_a",
            u64::from(xlayer.get()) | (u64::from(seq_id.get()) << 8),
            self.cvs.cvs_generation_epoch(xlayer),
            annex_a_value_space_fingerprint(&general),
            0,
        );
        if self.emitted_once.insert(key) {
            check_sequence_value_space(&general, offset, report);
        }
    }
}

pub(super) fn check_sequence_value_space(
    general: &SequenceHeaderGeneral,
    offset: ByteOffset,
    report: &mut ValidationReport,
) {
    let (profile_idc, level_idx) = (general.seq_profile_idc.get(), general.seq_level_idx.get());
    if general.seq_profile_idc.is_reserved() {
        emit_err!(report, offset, "annex-a/profile-reserved", "A.2"; "seq_profile_idc {profile_idc} is reserved (5..=30); it conforms to no AV2 profile defined in this version of the specification");
    } else if !general
        .seq_profile_idc
        .allows_chroma(general.chroma_format_idc)
    {
        emit_err!(report, offset, "annex-a/profile-chroma-format-mismatch", "A.2"; "chroma_format_idc {} is not in the allowed set of seq_profile_idc {profile_idc}", general.chroma_format_idc.get());
    }
    if is_reserved_level(level_idx) {
        emit_err!(report, offset, "annex-a/level-reserved", "A.4"; "seq_level_idx {level_idx} is reserved (22..=30); it maps to no AV2 level defined in this version of the specification");
    }
}

#[derive(Debug, Default)]
pub(super) struct AnnexAIopTracker {
    pub(super) window: Option<AnnexAIopWindow>,
    pub(super) pending: TuIopFacts,
}

#[derive(Debug, Default, Clone)]
pub(super) struct TuIopFacts {
    pub(super) distinct_xlayers: XLayerSet,
    pub(super) msdo: Option<(u32, ByteOffset)>,
    pub(super) msdo_profile_idc: Option<u8>,
    pub(super) local_lcr_present: bool,
    pub(super) has_clk: bool,
    pub(super) iop: Option<AnnexAIopState>,
    pub(super) max_embedded_layers: u32,
    pub(super) activated_global_count: Option<u32>,
    pub(super) anchor_offset: Option<ByteOffset>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AnnexAIopState {
    Single(InteroperabilityPoint),
    Mixed,
}

#[derive(Debug, Default, Clone)]
pub(super) struct AnnexAIopWindow {
    pub(super) distinct_xlayers: XLayerSet,
    pub(super) msdo_num_streams: Option<u32>,
    pub(super) msdo_profile_idc: Option<u8>,
    pub(super) local_lcr_present: bool,
    pub(super) activated_global_count: Option<u32>,
    pub(super) iop: Option<AnnexAIopState>,
    pub(super) max_embedded_layers: u32,
    pub(super) anchor_offset: ByteOffset,
    pub(super) cvs_start_tu: Option<u64>,
}

fn max_opt(slot: &mut Option<u32>, value: u32) {
    *slot = Some(slot.unwrap_or(0).max(value));
}

fn merge_iop(a: Option<AnnexAIopState>, b: Option<AnnexAIopState>) -> Option<AnnexAIopState> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(AnnexAIopState::Single(x)), Some(AnnexAIopState::Single(y))) if x == y => {
            Some(AnnexAIopState::Single(x))
        }
        _ => Some(AnnexAIopState::Mixed),
    }
}

impl AnnexAIopTracker {
    pub(super) fn note_xlayer(&mut self, xlayer: ExtendedLayerId) {
        if !xlayer.is_global() {
            self.pending.distinct_xlayers.insert(xlayer);
        }
    }
    pub(super) fn note_msdo(&mut self, num_streams: u32, profile_idc: u8, offset: ByteOffset) {
        let best = self
            .pending
            .msdo
            .map_or(num_streams, |(p, _)| p.max(num_streams));
        self.pending.msdo = Some((best, offset));
        self.pending.msdo_profile_idc = Some(profile_idc);
    }
    pub(super) fn note_global_lcr(&mut self, offset: ByteOffset) {
        self.pending.anchor_offset = Some(offset);
    }
    pub(super) fn note_local_lcr(&mut self) {
        self.pending.local_lcr_present = true;
    }
    pub(super) fn note_clk(&mut self) {
        self.pending.has_clk = true;
    }
    pub(super) fn note_activation(
        &mut self,
        profile_idc: u8,
        embedded_layers: u32,
        activated_global_count: Option<u32>,
        offset: ByteOffset,
    ) {
        self.pending.max_embedded_layers = self.pending.max_embedded_layers.max(embedded_layers);
        self.pending.anchor_offset = Some(offset);
        if let Some(count) = activated_global_count {
            max_opt(&mut self.pending.activated_global_count, count);
        }
        if let Some(iop) = interoperability_point(profile_idc) {
            self.pending.iop = merge_iop(self.pending.iop, Some(AnnexAIopState::Single(iop)));
        }
    }
    fn merge_pending_into(window: &mut AnnexAIopWindow, pending: &TuIopFacts, tu_index: u64) {
        window.distinct_xlayers.union_with(pending.distinct_xlayers);
        if let Some((num_streams, offset)) = pending.msdo {
            max_opt(&mut window.msdo_num_streams, num_streams);
            window.anchor_offset = offset;
        }
        if let Some(profile) = pending.msdo_profile_idc {
            window.msdo_profile_idc = Some(profile);
        }
        window.local_lcr_present |= pending.local_lcr_present;
        if let Some(count) = pending.activated_global_count {
            max_opt(&mut window.activated_global_count, count);
        }
        window.max_embedded_layers = window.max_embedded_layers.max(pending.max_embedded_layers);
        if let Some(offset) = pending.anchor_offset {
            window.anchor_offset = offset;
        }
        window.iop = merge_iop(window.iop, pending.iop);
        if pending.has_clk {
            window.cvs_start_tu.get_or_insert(tu_index);
        }
    }
}

impl ValidatorContext {
    pub(super) fn note_annex_a_iop_activation(
        &mut self,
        xlayer: ExtendedLayerId,
        activation_offset: ByteOffset,
        options: &ValidationOptions,
    ) {
        if options.has_external_hls() {
            return;
        }
        let Some((seq_id, general)) = self.frame_confirmed_activation_for(xlayer) else {
            return;
        };
        let offset = self
            .hls
            .sequence(xlayer, seq_id)
            .and_then(|s| s.offset)
            .unwrap_or(activation_offset);
        let global_cnt = self
            .lcr_associations
            .get(&(xlayer, seq_id))
            .filter(|a| a.lcr_is_global)
            .and_then(|a| a.global_record.as_ref())
            .map(|r| (r.info.xlayer_map & 0x7FFF_FFFF).count_ones());
        self.annex_a_iop.note_activation(
            general.seq_profile_idc.get(),
            u32::from(general.seq_max_mlayer_count.get()),
            global_cnt,
            offset,
        );
    }
    pub(super) fn commit_annex_a_iop_pending(
        &mut self,
        completed_tu: u64,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if self.annex_a_iop.pending.has_clk
            && self
                .annex_a_iop
                .window
                .as_ref()
                .and_then(|w| w.cvs_start_tu)
                .is_some_and(|s| s != completed_tu)
        {
            self.flush_annex_a_iop_window(options, report);
        }
        let pending = std::mem::take(&mut self.annex_a_iop.pending);
        let window = self
            .annex_a_iop
            .window
            .get_or_insert_with(AnnexAIopWindow::default);
        AnnexAIopTracker::merge_pending_into(window, &pending, completed_tu);
    }
    pub(super) fn flush_annex_a_iop_window(
        &mut self,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let Some(window) = self.annex_a_iop.window.take() else {
            return;
        };
        if !options.has_external_hls() {
            Self::evaluate_annex_a_iop_window(&window, report);
        }
    }
    fn evaluate_annex_a_iop_window(w: &AnnexAIopWindow, report: &mut ValidationReport) {
        let Some(iop) = (match w.msdo_profile_idc {
            Some(p) => interoperability_point(p),
            None => match w.iop {
                Some(AnnexAIopState::Single(iop)) => Some(iop),
                _ => None,
            },
        }) else {
            return;
        };
        let ext = w
            .msdo_num_streams
            .or(w.activated_global_count)
            .unwrap_or_else(|| (w.distinct_xlayers.len() as u32).max(1));
        let emb = w.max_embedded_layers.max(1);
        let (e, m, off, global_lcr) = (
            ext > 1,
            emb > 1,
            w.anchor_offset,
            w.activated_global_count.is_some(),
        );
        let (max_ext, max_emb, combo_ok) = match iop {
            InteroperabilityPoint::Iop0 => (4, 1, false),
            InteroperabilityPoint::Iop1 => (4, 2, false),
            InteroperabilityPoint::Iop2 => (4, 3, true),
        };
        let mut violations = Vec::new();
        if ext > max_ext {
            violations.push(format!(
                "{ext} extended layers exceed the maximum {max_ext}"
            ));
        }
        if emb > max_emb {
            violations.push(format!(
                "{emb} embedded layers exceed the maximum {max_emb}"
            ));
        }
        if e && m && !combo_ok {
            violations.push("more than one extended layer and more than one embedded layer (the Extended-and-Embedded combination is not permitted)".to_owned());
        }
        if !violations.is_empty() {
            emit_err!(report, off, "annex-a/layer-budget-exceeds-iop", "A.2"; "Annex A Table A.3: interoperability point {} layer budget exceeded: {}", iop.value(), violations.join("; "));
        }
        match iop {
            InteroperabilityPoint::Iop0 | InteroperabilityPoint::Iop1
                if e && (!m || matches!(iop, InteroperabilityPoint::Iop0))
                    && w.msdo_num_streams.is_none() =>
            {
                emit_err!(report, off, "annex-a/msdo-required-for-iop", "A.2"; "Annex A Table A.4: the coded video sequence has more than one extended layer ({ext}) but contains no OBU_MSDO, which the activated profile's interoperability point requires");
            }
            InteroperabilityPoint::Iop1 if m && !e && !w.local_lcr_present => {
                emit_err!(report, off, "annex-a/lcr-required-for-iop", "A.2"; "Annex A Table A.4: interoperability point 1 with more than one embedded layer requires a local OBU_LAYER_CONFIGURATION_RECORD, but none is present in the coded video sequence");
            }
            InteroperabilityPoint::Iop2 => match (e, m) {
                (true, false) if w.msdo_num_streams.is_none() && !global_lcr => {
                    emit_err!(report, off, "annex-a/msdo-required-for-iop", "A.2"; "Annex A Table A.4: interoperability point 2 with more than one extended layer ({ext}) requires an OBU_MSDO or an activated global OBU_LAYER_CONFIGURATION_RECORD, but neither is present in the coded video sequence");
                }
                (false, true) if !global_lcr && !w.local_lcr_present => {
                    emit_err!(report, off, "annex-a/lcr-required-for-iop", "A.2"; "Annex A Table A.4: interoperability point 2 with more than one embedded layer requires a local or activated global OBU_LAYER_CONFIGURATION_RECORD, but none is present in the coded video sequence");
                }
                (true, true)
                    if !((w.msdo_num_streams.is_some() && w.local_lcr_present) || global_lcr) =>
                {
                    emit_err!(report, off, "annex-a/lcr-required-for-iop", "A.2"; "Annex A Table A.4: interoperability point 2 with more than one extended layer and more than one embedded layer requires either an OBU_MSDO plus a local OBU_LAYER_CONFIGURATION_RECORD, or an activated global OBU_LAYER_CONFIGURATION_RECORD, but neither combination is present in the coded video sequence");
                }
                _ => {}
            },
            _ => {}
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct FrameAllocations {
    pub(super) latest: Option<MultistreamDecoderOperation>,
    multistream: bool,
    saw_msdo: bool,
    limits_seen: [u8; 32],
    pending: Vec<Diagnostic>,
}

impl FrameAllocations {
    pub(super) fn note_msdo(&mut self) {
        self.saw_msdo = true;
        self.latest = None;
    }
    pub(super) fn complete_temporal_unit(&mut self, is_rap: bool, report: &mut ValidationReport) {
        if is_rap {
            self.multistream = self.saw_msdo;
        }
        self.saw_msdo = false;
        if !self.pending.is_empty() {
            if self.multistream {
                report.diagnostics.append(&mut self.pending);
            } else {
                self.pending.clear();
            }
            self.limits_seen.fill(0);
        }
    }
    pub(super) fn check_frame(
        &mut self,
        frame: Option<&FrameHeaderCore>,
        sequence: &SequenceHeader,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        let size = frame.and_then(|f| f.frame_size);
        let level = sequence.general.seq_level_idx.get();
        let Some(native) = level_limits(level) else {
            return;
        };
        let layer = obu.header.extended_layer_id;
        let has_msdo = self.latest.is_some();
        let alloc = self
            .latest
            .as_ref()
            .and_then(|m| m.frame_level_limits(level, layer))
            .unwrap_or(native);
        let mut check = |idx: u8,
                         metric: &str,
                         name: &str,
                         rule: &'static str,
                         value: u64,
                         max: u64,
                         scaled: u64| {
            if value > scaled {
                self.record_excess(
                    idx,
                    metric,
                    name,
                    rule,
                    value,
                    (max, scaled),
                    level,
                    obu,
                    report,
                );
            }
        };
        if let Some(s) = size {
            let (w, h) = (u64::from(s.width), u64::from(s.height));
            check(
                0,
                "FrameWidth",
                "MaxHSize",
                "annex-a/frame-size-exceeds-level",
                w,
                u64::from(native.max_width),
                u64::from(alloc.max_width),
            );
            check(
                1,
                "FrameHeight",
                "MaxVSize",
                "annex-a/frame-size-exceeds-level",
                h,
                u64::from(native.max_height),
                u64::from(alloc.max_height),
            );
            check(
                2,
                "FrameWidth * FrameHeight",
                "MaxPicSize",
                "annex-a/frame-size-exceeds-level",
                w * h,
                native.max_pic_size,
                alloc.max_pic_size,
            );
        }
        if let Some(t) = frame.and_then(|c| c.tile_info.as_ref()) {
            let cols = u64::from(t.tile_cols);
            check(
                3,
                "NumTiles",
                "MaxTiles",
                "annex-a/tile-count-exceeds-level",
                cols * u64::from(t.tile_rows),
                u64::from(native.max_tiles),
                u64::from(alloc.max_tiles),
            );
            check(
                4,
                "TileCols",
                "MaxTileCols",
                "annex-a/tile-count-exceeds-level",
                cols,
                u64::from(native.max_tile_cols),
                u64::from(alloc.max_tile_cols),
            );
            // TODO(spec: AV2-A-LEVELS-TIERS): check the Annex A.4 per-tile width and area limits.
        }
        let native_refs = native.excess_ref_frames(sequence, frame);
        let alloc_refs = if has_msdo {
            alloc.excess_ref_frames(sequence, frame)
        } else {
            native_refs
        };
        if let Some((count, _)) = native_refs.or(alloc_refs) {
            check(
                5,
                "NumRefFrames",
                "MaxLevelRefFrames",
                "annex-a/reference-count-exceeds-level",
                u64::from(count),
                u64::from(native_refs.map_or(count, |(_, m)| m)),
                u64::from(alloc_refs.map_or(count, |(_, m)| m)),
            );
        }
        if let Some(s) = size
            && (s.width < MIN_FRAME_DIMENSION || s.height < MIN_FRAME_DIMENSION)
        {
            emit_err!(report, obu.offset, "annex-a/frame-size-below-minimum", "A.4"; "FrameWidth {} / FrameHeight {} must both be at least {MIN_FRAME_DIMENSION} for seq_level_idx {level}", s.width, s.height);
        }
    }

    #[cold]
    #[expect(clippy::too_many_arguments)]
    fn record_excess(
        &mut self,
        idx: u8,
        metric: &str,
        name: &str,
        rule: &'static str,
        value: u64,
        (native, scaled): (u64, u64),
        level: u8,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        let (output, bound, source) = if value > native {
            (&mut report.diagnostics, native, "sequence level")
        } else {
            let seen = &mut self.limits_seen[usize::from(obu.header.extended_layer_id.get())];
            let mask = 1 << idx;
            if *seen & mask != 0 {
                return;
            }
            *seen |= mask;
            (&mut self.pending, scaled, "MSDO allocation")
        };
        output.push(diag_err!(obu.offset, rule, "A.4"; "{metric} {value} exceeds {name} {bound} under the {source} for extended layer {} (seq_level_idx {level})", obu.header.extended_layer_id.get()));
    }
}

#[derive(Debug)]
pub(super) struct StoredSequenceHeader {
    pub(super) header: SequenceHeader,
    pub(super) offset: Option<ByteOffset>,
    pub(super) fingerprint: u64,
}

#[derive(Debug, Default)]
pub(super) struct LayerHls {
    pub(super) sequences: [Option<Box<StoredSequenceHeader>>; MAX_SEQ_NUM as usize],
    mfh: MfhSlotTable,
    pub(super) qm: QuantizerMatrixState,
    pub(super) film_grain: FilmGrainState,
}

#[derive(Debug, Default)]
pub(super) struct HlsAvailabilityStore {
    pub(super) layers: [Option<Box<LayerHls>>; GLOBAL_XLAYER_ID.get() as usize + 1],
    pub(super) global_lcr_xlayer_maps: [Option<u32>; 8],
    pub(super) local_lcr_parents: BTreeMap<(ExtendedLayerId, u8), u8>,
    pub(super) global_lcr_details: BTreeMap<(u8, ExtendedLayerId), LcrLayerDetails>,
    pub(super) local_lcr_details: BTreeMap<(ExtendedLayerId, u8), LcrLayerDetails>,
    pub(super) local_atlases: [u8; 32],
}

impl HlsAvailabilityStore {
    pub(super) fn layer(&self, x: ExtendedLayerId) -> Option<&LayerHls> {
        self.layers[usize::from(x.get())].as_deref()
    }
    pub(super) fn layer_mut(&mut self, x: ExtendedLayerId) -> &mut LayerHls {
        self.layers[usize::from(x.get())].get_or_insert_default()
    }
    pub(super) fn sequence(
        &self,
        x: ExtendedLayerId,
        id: SequenceHeaderId,
    ) -> Option<&StoredSequenceHeader> {
        self.layer(x)?.sequences[usize::from(id.get())].as_deref()
    }
    pub(super) fn sequence_header(
        &self,
        x: ExtendedLayerId,
        id: SequenceHeaderId,
    ) -> Option<&SequenceHeader> {
        self.sequence(x, id).map(|s| &s.header)
    }
    pub(super) fn resolve_sequence_header(
        &self,
        id: u32,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) -> Option<SequenceHeaderId> {
        if let Some(id) = SequenceHeaderId::try_new(id)
            && self.sequence(obu.header.extended_layer_id, id).is_some()
        {
            return Some(id);
        }
        if let ExternalHlsMode::Provided(set) = &options.external_hls
            && set.has_sequence_header(id)
        {
            return None;
        }
        let disabled = matches!(options.external_hls, ExternalHlsMode::Disabled);
        let note = if disabled {
            " (external HLS is disabled)"
        } else {
            " in-band or through the supplied external HLS"
        };
        if obu.header.obu_type == ObuType::MultiFrameHeader {
            emit_err!(report, obu.offset, "mfh/sequence-header-unavailable", "7.3.8.6"; "multi-frame header references mfh_seq_header_id {id}, but no sequence header with that id is available{note}");
        } else {
            emit_err!(report, obu.offset, "hls/unavailable-sequence-header", "7.3.8.6"; "frame header references sequence header {id}, but no sequence header with that id is available{note}");
        }
        if disabled {
            emit_warn!(report, obu.offset, "hls/external-hls-disabled", "7.3.8.1"; "sequence header {id} is not available in-band and external HLS is disabled; supply it via ValidationOptions if it is provided through external means");
        }
        None
    }
    pub(super) fn save_multi_frame_header(
        &mut self,
        obu: &ObuEnvelope<'_>,
        mfh: &splot_core::hls::MultiFrameHeader,
    ) -> Option<MfhId> {
        self.layer_mut(obu.header.extended_layer_id)
            .mfh
            .save_from_obu(obu, mfh)
    }
    pub(super) fn multi_frame_header(
        &self,
        x: ExtendedLayerId,
        id: MfhId,
    ) -> Option<&MultiFrameHeaderRecord> {
        self.layer(x)?.mfh.get(id)
    }
    pub(super) fn frame_mfh_record(
        &self,
        x: ExtendedLayerId,
        mfh_id: MfhId,
        seq_id: SequenceHeaderId,
    ) -> Option<&MultiFrameHeaderRecord> {
        self.multi_frame_header(x, mfh_id)
            .filter(|r| r.mfh_seq_header_id == seq_id)
    }
    pub(super) fn record_global_lcr(&mut self, global_id: u8, xlayer_map: u32) {
        if let Some(slot) = self.global_lcr_xlayer_maps.get_mut(usize::from(global_id)) {
            *slot = Some(xlayer_map);
        }
    }
    pub(super) fn global_lcr_xlayer_map(&self, global_id: u8) -> Option<u32> {
        self.global_lcr_xlayer_maps
            .get(usize::from(global_id))
            .copied()
            .flatten()
    }
    pub(super) fn record_local_lcr(&mut self, x: ExtendedLayerId, local_id: u8, global_id: u8) {
        self.local_lcr_parents.insert((x, local_id), global_id);
    }
    pub(super) fn has_local_lcr(&self, x: ExtendedLayerId, local_id: u8) -> bool {
        self.local_lcr_parents.contains_key(&(x, local_id))
    }
    pub(super) fn clear_global_lcr_details(&mut self, global_id: u8) {
        self.global_lcr_details
            .retain(|(id, _), _| *id != global_id);
    }
    pub(super) fn clear_local_lcr_details(&mut self, x: ExtendedLayerId, local_id: u8) {
        self.local_lcr_details.remove(&(x, local_id));
    }
    pub(super) fn record_local_atlas(&mut self, x: ExtendedLayerId, atlas_id: u8) {
        if atlas_id < 8 {
            self.local_atlases[usize::from(x.get())] |= 1u8 << atlas_id;
        }
    }
    pub(super) fn has_local_atlas(&self, x: ExtendedLayerId, atlas_id: u8) -> bool {
        atlas_id < 8 && (self.local_atlases[usize::from(x.get())] & (1u8 << atlas_id)) != 0
    }
    pub(super) fn load_sequences(&mut self, objects: &ExternalHlsObjects) {
        for (&(xlayer, id), header) in &objects.sequences {
            self.layer_mut(xlayer).sequences[usize::from(id.get())] =
                Some(Box::new(StoredSequenceHeader {
                    header: header.header.as_ref().clone(),
                    offset: None,
                    fingerprint: header.fingerprint,
                }));
        }
    }
}

pub(super) fn external_declares_sequence_header(options: &ValidationOptions) -> bool {
    matches!(&options.external_hls, ExternalHlsMode::Provided(set) if set.declares_any_sequence_header())
}

impl ValidatorContext {
    pub(super) fn observe_multi_frame_header(
        &mut self,
        obu: &ObuEnvelope<'_>,
        mfh: &splot_core::hls::MultiFrameHeader,
        tail_ok: bool,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if !mfh.seq_header_id_in_range() {
            return;
        }
        let id = mfh.mfh_seq_header_id;
        let resolved = self.hls.resolve_sequence_header(id, obu, options, report);
        if tail_ok && let Some(mfh_id) = self.hls.save_multi_frame_header(obu, mfh) {
            let x = obu.header.extended_layer_id;
            self.rap_replay
                .note_resend(RapHlsKey::MultiFrameHeader(x, mfh_id.get()), x);
            if resolved.is_some() {
                self.note_rap_reference(RapHlsKey::SequenceHeader(x, id), x, obu.offset);
            }
        }
    }
    pub(super) fn observe_atlas_segment(&mut self, obu: &ObuEnvelope<'_>, atlas_segment_id: u8) {
        let x = obu.header.extended_layer_id;
        if !x.is_global() {
            self.hls.record_local_atlas(x, atlas_segment_id);
            self.rap_replay.note_resend(
                RapHlsKey::Atlas {
                    xlayer: x.get(),
                    id: atlas_segment_id,
                },
                x,
            );
        }
    }
    pub(crate) fn with_options(options: &ValidationOptions) -> Self {
        let mut context = Self::default();
        let ExternalHlsMode::Objects(objects) = &options.external_hls else {
            return context;
        };
        context.hls.load_sequences(objects);
        for ops in objects.operating_points.values() {
            context.ops.apply(
                ops.xlayer_id,
                ops.ops_id,
                false,
                Some(OperatingPointSetRecord {
                    ops_id: ops.ops_id,
                    ops_cnt: ops.ops_cnt,
                    offset: None,
                    explicit_entries: ops_explicit_entries(ops),
                }),
            );
        }
        context
    }
}

pub(crate) fn parse_external_hls(bytes: &[u8]) -> Result<ExternalHlsObjects, ExternalHlsError> {
    if bytes.is_empty() {
        return Err(ExternalHlsError::Empty);
    }
    let (mut sequences, mut operating_points) = (BTreeMap::new(), BTreeMap::new());
    let mut cursor = AnnexBObuCursor::new(bytes, ByteOffset::new(0));
    let context = ValidatorContext::default();
    let check_report = |report: ValidationReport| {
        report
            .diagnostics
            .into_iter()
            .find(|d| d.severity == crate::Severity::Error)
            .map_or(Ok(()), |e| {
                Err(ExternalHlsError::InvalidObject(Box::new(e)))
            })
    };
    while let Some(obu) = cursor.next_obu()? {
        let offset = obu.offset;
        if !matches!(
            obu.header.obu_type,
            ObuType::SequenceHeader | ObuType::OperatingPointSet
        ) {
            return Err(ExternalHlsError::Unsupported {
                offset,
                reason: "Supply only sequence headers and operating point sets.",
            });
        }
        let mut report = ValidationReport::new();
        let parsed = ParsedObuPayload::parse(&obu);
        run_obu_checks(&obu, &parsed, &mut report);
        let xlayer = obu.header.extended_layer_id;
        match parsed {
            ParsedObuPayload::SequenceHeader(Ok(crate::checks::ParsedSequenceHeader {
                header: Some(sequence),
                tail: Some(Ok(())),
                ..
            })) => {
                if sequence.general.seq_lcr_id.get() != 0 {
                    return Err(ExternalHlsError::Unsupported {
                        offset,
                        reason: "The sequence header requires a layer configuration record.",
                    });
                }
                check_sequence_value_space(&sequence.general, offset, &mut report);
                check_report(report)?;
                let key = (xlayer, sequence.general.seq_header_id);
                let def = ExternalSequenceHeader {
                    header: sequence,
                    fingerprint: payload_fingerprint(obu.payload),
                };
                if sequences.insert(key, def).is_some() {
                    return Err(ExternalHlsError::Duplicate { offset });
                }
            }
            ParsedObuPayload::OperatingPointSet(Ok((ops, Ok(())))) => {
                if ops.reset_flag || ops.ops_cnt == 0 {
                    return Err(ExternalHlsError::Unsupported {
                        offset,
                        reason: "Supply a definition without an operating point set reset.",
                    });
                }
                if ops.payloads.iter().any(|p| {
                    p.xlayer_entries
                        .iter()
                        .any(|e| matches!(e.mlayer, OpsMlayerSource::Inherited { .. }))
                }) {
                    return Err(ExternalHlsError::Unsupported {
                        offset,
                        reason: "Supply operating points without inherited layer configuration.",
                    });
                }
                context.check_operating_point_set_semantics(&obu, &ops, &mut report);
                check_ops_level_tier_value_space(&obu, &ops, &mut report);
                check_report(report)?;
                if operating_points.insert((xlayer, ops.ops_id), ops).is_some() {
                    return Err(ExternalHlsError::Duplicate { offset });
                }
            }
            ParsedObuPayload::SequenceHeader(
                Ok(crate::checks::ParsedSequenceHeader {
                    tail: Some(Err(e)), ..
                })
                | Err(e),
            )
            | ParsedObuPayload::OperatingPointSet(Ok((_, Err(e))) | Err(e)) => {
                return Err(ExternalHlsError::from(e));
            }
            _ => {
                return Err(ExternalHlsError::Unsupported {
                    offset,
                    reason: "Splot cannot parse the full OBU payload.",
                });
            }
        }
    }
    Ok(ExternalHlsObjects {
        sequences,
        operating_points,
    })
}
