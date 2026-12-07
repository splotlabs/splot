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
        let prior_first_tu = self.per_xlayer[idx].and_then(|s| s.first_tu);
        let prior_reported = self.per_xlayer[idx].is_some_and(|s| s.reported);
        let tu_seen = self.per_xlayer_tu[idx];
        if tu_seen.is_empty() {
            self.per_xlayer[idx] = None;
            return;
        }
        let reported = prior_reported && prior_first_tu == Some(tu_index);
        self.per_xlayer[idx] = Some(DistinctMlayerState {
            seen: tu_seen,
            first_tu: Some(tu_index),
            reported,
        });
    }

    pub(super) fn advance_temporal_unit(&mut self) {
        for xlayer in self.tu_xlayers.iter() {
            self.per_xlayer_tu[usize::from(xlayer.get())] = MLayerSet::default();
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
        if state.seen.insert(mlayer) {
            Some((state.seen.len(), first_tu))
        } else {
            None
        }
    }

    pub(super) fn mark_reported(&mut self, xlayer: ExtendedLayerId) {
        self.per_xlayer[usize::from(xlayer.get())]
            .get_or_insert_default()
            .reported = true;
    }

    pub(super) fn current_count(&self, xlayer: ExtendedLayerId) -> Option<(usize, u64)> {
        let state = self.per_xlayer[usize::from(xlayer.get())].as_ref()?;
        if state.reported {
            return None;
        }
        let first_tu = state.first_tu?;
        if state.seen.is_empty() {
            return None;
        }
        Some((state.seen.len(), first_tu))
    }
}

impl ValidatorContext {
    pub(super) fn active_general_for(
        &self,
        xlayer: ExtendedLayerId,
    ) -> Option<(SequenceHeaderId, SequenceHeaderGeneral)> {
        let id = self.active_sequence_by_xlayer[usize::from(xlayer.get())]?;
        let header = self.hls.sequence_header(xlayer, id)?;
        Some((id, header.general))
    }

    pub(super) fn frame_confirmed_xlayers_in_current_cmvs(&self) -> XLayerSet {
        let Some(cmvs_start) = self.cmvs.current_cmvs_start_tu_index() else {
            return XLayerSet::default();
        };
        let mut result = XLayerSet::default();
        for xlayer in self.frame_confirmed_xlayers.iter() {
            if self.frame_confirmed_activation_tu[usize::from(xlayer.get())]
                .is_some_and(|tu| tu >= cmvs_start)
            {
                result.insert(xlayer);
            }
        }
        result
    }

    pub(super) fn agreement_activation_for(
        &self,
        xlayer: ExtendedLayerId,
    ) -> Option<(SequenceHeaderId, SequenceHeaderGeneral)> {
        let resolved = self.active_general_for(xlayer)?;
        if self.frame_confirmed_xlayers.contains(xlayer)
            || self
                .hls
                .layer(xlayer)
                .is_some_and(|layer| layer.sequences.iter().flatten().count() == 1)
        {
            Some(resolved)
        } else {
            None
        }
    }

    pub(super) fn frame_confirmed_activation_for(
        &self,
        xlayer: ExtendedLayerId,
    ) -> Option<(SequenceHeaderId, SequenceHeaderGeneral)> {
        if !self.frame_confirmed_xlayers.contains(xlayer) {
            return None;
        }
        self.active_general_for(xlayer)
    }

    pub(super) fn on_sequence_activation(
        &mut self,
        xlayer: ExtendedLayerId,
        activation_offset: ByteOffset,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        self.check_annex_a_value_space(xlayer, report);
        self.check_lcr_dependency_agreement(xlayer, options, report);
        self.check_lcr_ptl_ceilings(xlayer, options, report);
        self.check_lcr_rep_info_agreement(xlayer, options, report);
        self.check_lcr_expected_dims_bounds(xlayer, options, report);
        if external_declares_sequence_header(options) {
            return;
        }
        let mut pending: Vec<(ByteOffset, u8, Vec<OpsExplicitEntry>)> = Vec::new();
        for bucket in [xlayer, GLOBAL_XLAYER_ID] {
            for record in self.ops.records_for(bucket) {
                let relevant: Vec<OpsExplicitEntry> = record
                    .explicit_entries
                    .iter()
                    .filter(|entry| entry.xlayer_id == xlayer)
                    .cloned()
                    .collect();
                if !relevant.is_empty() {
                    pending.push((
                        record.offset.unwrap_or(activation_offset),
                        record.ops_id,
                        relevant,
                    ));
                }
            }
        }
        for (offset, ops_id, entries) in pending {
            self.check_ops_entries_against_active(offset, ops_id, &entries, options, report);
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
        let general = sequence_header.general;

        if !sequence_header_can_activate(obu) {
            return;
        }

        self.rap_replay.note_resend(
            RapHlsKey::SequenceHeader(
                obu.header.extended_layer_id,
                u32::from(general.seq_header_id.get()),
            ),
            obu.header.extended_layer_id,
        );

        self.check_seq_lcr_reference(obu, general.seq_lcr_id.get(), options, report);
        self.note_seq_lcr_rap_reference(obu, general.seq_lcr_id.get());

        let seq_header_id = general.seq_header_id;
        let xlayer = obu.header.extended_layer_id;
        let fingerprint = payload_fingerprint(obu.payload);

        let tu_index = self.cvs.tu_index;
        match self.sequence_fingerprints.entry((xlayer, seq_header_id)) {
            Entry::Vacant(slot) => {
                slot.insert((fingerprint, tu_index));
            }
            Entry::Occupied(mut slot) => {
                let (stored_fingerprint, stored_tu) = *slot.get();
                if stored_fingerprint != fingerprint {
                    let diagnostic = Diagnostic::error(
                        "hls/repeated-sequence-header-not-identical",
                        format!(
                            "activated sequence header seq_header_id {} for obu_xlayer_id {} \
                             is repeated with different payload bytes",
                            seq_header_id.get(),
                            xlayer.get()
                        ),
                    )
                    .with_spec_section("7.3.6")
                    .with_byte_offset(obu.offset);
                    self.cvs
                        .defer_or_emit(xlayer, stored_tu, diagnostic, report);
                }
                slot.insert((fingerprint, tu_index));
            }
        }

        let new_general = sequence_header.general;
        let slot = &mut self.hls.layer_mut(xlayer).sequences[usize::from(seq_header_id.get())];
        let previous_general = if let Some(existing) = slot.as_deref_mut() {
            let old = existing.header.general;
            existing.header = sequence_header;
            existing.offset = Some(obu.offset);
            existing.fingerprint = fingerprint;
            Some(old)
        } else {
            *slot = Some(Box::new(StoredSequenceHeader {
                header: sequence_header,
                offset: Some(obu.offset),
                fingerprint,
            }));
            None
        };
        self.active_sequence_by_xlayer[usize::from(xlayer.get())].get_or_insert(seq_header_id);

        self.snapshot_lcr_association(xlayer, seq_header_id, new_general.seq_lcr_id.get());

        let agreement_inputs_changed = previous_general.is_some_and(|old| {
            old.mlayer_dependency_map != new_general.mlayer_dependency_map
                || old.tlayer_dependency_map != new_general.tlayer_dependency_map
                || old.seq_lcr_id != new_general.seq_lcr_id
        });
        if agreement_inputs_changed {
            let seq_tag = u64::from(xlayer.get()) | (u64::from(seq_header_id.get()) << 8);
            self.emitted_once
                .retain(|key| !(key.0.starts_with("dep_") && key.4 == seq_tag));
        }
        let external_hls_suppresses = external_declares_sequence_header(options);
        if self.active_sequence_by_xlayer[usize::from(xlayer.get())] == Some(seq_header_id) {
            self.on_sequence_activation(xlayer, obu.offset, options, report);
            self.check_monotonic_output_order_agreement(xlayer, obu.offset, options, report);
            if !external_hls_suppresses {
                let byte_offset = obu.offset.saturating_add(1);
                self.retroactive_distinct_mlayer_check(xlayer, byte_offset, report);
            }
        }
    }

    pub(super) fn validate_active_sequence_limits(
        &self,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if !requires_active_sequence(obu) {
            return;
        }

        if external_declares_sequence_header(options) {
            return;
        }

        let Some(seq_header_id) =
            self.active_sequence_by_xlayer[usize::from(obu.header.extended_layer_id.get())]
        else {
            report.push(sequence_state_error(
                "sequence-state/no-active-sequence-header",
                "7.3.8",
                obu,
                None,
                format!(
                    "{} uses obu_xlayer_id {} before an active sequence header is available",
                    obu.header.obu_type.spec_name(),
                    obu.header.extended_layer_id.get()
                ),
            ));
            return;
        };

        let Some(sequence_header) = self
            .hls
            .sequence_header(obu.header.extended_layer_id, seq_header_id)
        else {
            report.push(sequence_state_error(
                "sequence-state/unknown-sequence-header-id",
                "7.3.8",
                obu,
                None,
                format!(
                    "active seq_header_id {} for obu_xlayer_id {} is unavailable",
                    seq_header_id.get(),
                    obu.header.extended_layer_id.get()
                ),
            ));
            return;
        };

        let (max_tlayer_id, max_mlayer_id) = self.frame_confirmed_activated_limits
            [usize::from(obu.header.extended_layer_id.get())]
        .unwrap_or((
            sequence_header.general.max_tlayer_id,
            sequence_header.general.max_mlayer_id,
        ));

        if obu.header.temporal_layer_id > max_tlayer_id {
            report.push(sequence_state_error(
                "sequence-state/tlayer-exceeds-max",
                "6.2.2",
                obu,
                Some(BitOffset::from_bits(6)),
                format!(
                    "obu_tlayer_id {} exceeds active sequence max_tlayer_id {}",
                    obu.header.temporal_layer_id.get(),
                    max_tlayer_id.get()
                ),
            ));
        }

        if obu.header.embedded_layer_id > max_mlayer_id {
            let byte_offset = obu.offset.saturating_add(1);
            report.push(
                Diagnostic::error(
                    "sequence-state/mlayer-exceeds-max",
                    format!(
                        "obu_mlayer_id {} exceeds active sequence max_mlayer_id {}",
                        obu.header.embedded_layer_id.get(),
                        max_mlayer_id.get()
                    ),
                )
                .with_spec_section("6.2.2")
                .with_byte_offset(byte_offset)
                .with_bit_offset(BitOffset::from_bits(0)),
            );
        }
    }

    pub(super) fn count_distinct_mlayer(
        &mut self,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if obu.header.extended_layer_id.is_global() {
            return;
        }

        if external_declares_sequence_header(options) {
            return;
        }

        let xlayer = obu.header.extended_layer_id;
        let tu_index = self.cvs.tu_index;
        let Some((new_count, first_tu)) =
            self.distinct_mlayer
                .observe(xlayer, obu.header.embedded_layer_id, tu_index)
        else {
            return;
        };

        let Some((seq_header_id, general)) = self.active_general_for(xlayer) else {
            return;
        };
        let byte_offset = obu.offset.saturating_add(1);
        self.emit_distinct_mlayer_exceedance(
            xlayer,
            (new_count, first_tu),
            (seq_header_id, general.seq_max_mlayer_count.get()),
            byte_offset,
            report,
        );
    }

    pub(super) fn retroactive_distinct_mlayer_check(
        &mut self,
        xlayer: ExtendedLayerId,
        byte_offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        let Some((count, first_tu)) = self.distinct_mlayer.current_count(xlayer) else {
            return;
        };
        let Some((seq_header_id, general)) = self.active_general_for(xlayer) else {
            return;
        };
        self.emit_distinct_mlayer_exceedance(
            xlayer,
            (count, first_tu),
            (seq_header_id, general.seq_max_mlayer_count.get()),
            byte_offset,
            report,
        );
    }

    pub(super) fn emit_distinct_mlayer_exceedance(
        &mut self,
        xlayer: ExtendedLayerId,
        count_and_first_tu: (usize, u64),
        active_header: (SequenceHeaderId, u8),
        byte_offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        let (count, first_tu) = count_and_first_tu;
        let (seq_header_id, max_mlayer_cnt) = active_header;
        let max = usize::from(max_mlayer_cnt);
        if count <= max {
            return;
        }
        let diagnostic = Diagnostic::error(
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
            format!(
                "the coded video sequence for obu_xlayer_id {} carries {} distinct \
                 obu_mlayer_id values, exceeding SeqMaxMlayerCnt {} of the active \
                 sequence header {}",
                xlayer.get(),
                count,
                max,
                seq_header_id.get()
            ),
        )
        .with_spec_section("6.4.1")
        .with_byte_offset(byte_offset)
        .with_bit_offset(BitOffset::from_bits(0));
        self.cvs.defer_or_emit(xlayer, first_tu, diagnostic, report);
        self.distinct_mlayer.mark_reported(xlayer);
    }
}

pub(super) const HIGH_TIER_MIN_LEVEL_IDX: u8 = 4;

pub(super) fn annex_a_value_space_fingerprint(general: &SequenceHeaderGeneral) -> u64 {
    u64::from_le_bytes([
        general.seq_profile_idc.get(),
        general.chroma_format_idc.get(),
        general.bit_depth_idc.get(),
        u8::from(matches!(general.seq_tier, Tier::High)),
        general.seq_level_idx.get(),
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
    for payload in &ops.payloads {
        for entry in &payload.xlayer_entries {
            let Some(ptl) = entry.ptl_info.as_ref() else {
                continue;
            };
            if ptl.seq_profile_idc.is_reserved() {
                report.err(
                    "annex-a/profile-reserved",
                    "A.2",
                    obu.offset,
                    format!(
                        "ops_seq_profile_idc {} for extended layer {} in OPS {} operating \
                             point {} is reserved (5..=30); it conforms to no AV2 profile defined \
                             in this version of the specification",
                        ptl.seq_profile_idc.get(),
                        entry.xlayer_id.get(),
                        ops.ops_id,
                        payload.index
                    ),
                );
            }
            if is_reserved_level(ptl.level_idx) {
                report.err(
                    "annex-a/level-reserved",
                    "A.4",
                    obu.offset,
                    format!(
                        "ops_level_idx {} for extended layer {} in OPS {} operating point {} \
                             is reserved (22..=30); it maps to no AV2 level defined in this \
                             version of the specification",
                        ptl.level_idx,
                        entry.xlayer_id.get(),
                        ops.ops_id,
                        payload.index
                    ),
                );
            }
            if ptl.tier_flag && ptl.level_idx < HIGH_TIER_MIN_LEVEL_IDX {
                report.warn(
                    "annex-a/high-tier-below-4-0",
                    "A.4",
                    obu.offset,
                    format!(
                        "ops_tier_flag is High (1) with ops_level_idx {} below level 4.0 \
                             (LevelIdx 4) for extended layer {} in OPS {} operating point {}; the \
                             Table A.9 NOTE states High tier can only be signaled for level 4.0 \
                             and above (advisory: the source is an informative NOTE)",
                        ptl.level_idx,
                        entry.xlayer_id.get(),
                        ops.ops_id,
                        payload.index
                    ),
                );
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
        if !self.frame_confirmed_xlayers.contains(xlayer) {
            return;
        }
        let Some((seq_header_id, general)) = self.active_general_for(xlayer) else {
            return;
        };
        let Some(offset) = self
            .hls
            .sequence(xlayer, seq_header_id)
            .and_then(|stored| stored.offset)
        else {
            return;
        };
        let epoch = self.cvs.cvs_generation_epoch(xlayer);
        let fingerprint = annex_a_value_space_fingerprint(&general);
        let key = (
            "annex_a",
            u64::from(xlayer.get()) | (u64::from(seq_header_id.get()) << 8),
            epoch,
            fingerprint,
            0,
        );
        if !self.emitted_once.insert(key) {
            return;
        }

        check_sequence_value_space(&general, offset, report);
    }
}

pub(super) fn check_sequence_value_space(
    general: &SequenceHeaderGeneral,
    offset: ByteOffset,
    report: &mut ValidationReport,
) {
    let profile_idc = general.seq_profile_idc.get();
    let level_idx = general.seq_level_idx.get();

    if general.seq_profile_idc.is_reserved() {
        report.err(
            "annex-a/profile-reserved",
            "A.2",
            offset,
            format!(
                "seq_profile_idc {profile_idc} is reserved (5..=30); it conforms to no \
                     AV2 profile defined in this version of the specification"
            ),
        );
    } else if !general
        .seq_profile_idc
        .allows_chroma(general.chroma_format_idc)
    {
        report.err(
            "annex-a/profile-chroma-format-mismatch",
            "A.2",
            offset,
            format!(
                "chroma_format_idc {} is not in the allowed set of seq_profile_idc {}",
                general.chroma_format_idc.get(),
                profile_idc
            ),
        );
    }

    if is_reserved_level(level_idx) {
        report.err(
            "annex-a/level-reserved",
            "A.4",
            offset,
            format!(
                "seq_level_idx {level_idx} is reserved (22..=30); it maps to no AV2 level \
                     defined in this version of the specification"
            ),
        );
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

#[derive(Debug, Clone)]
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

impl Default for AnnexAIopWindow {
    fn default() -> Self {
        Self {
            distinct_xlayers: XLayerSet::default(),
            msdo_num_streams: None,
            msdo_profile_idc: None,
            local_lcr_present: false,
            activated_global_count: None,
            iop: None,
            max_embedded_layers: 0,
            anchor_offset: ByteOffset::new(0),
            cvs_start_tu: None,
        }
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
            .map_or(num_streams, |(prev, _)| prev.max(num_streams));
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
            self.pending.activated_global_count =
                Some(self.pending.activated_global_count.unwrap_or(0).max(count));
        }
        if let Some(iop) = interoperability_point(profile_idc) {
            self.pending.iop = Some(match self.pending.iop {
                None => AnnexAIopState::Single(iop),
                Some(AnnexAIopState::Single(existing)) if existing == iop => {
                    AnnexAIopState::Single(existing)
                }
                Some(_) => AnnexAIopState::Mixed,
            });
        }
    }

    pub(super) fn pending_starts_new_cvs(&self, tu_index: u64) -> bool {
        self.pending.has_clk
            && matches!(
                self.window.as_ref().and_then(|w| w.cvs_start_tu),
                Some(start) if start != tu_index
            )
    }

    pub(super) fn merge_pending_into(
        window: &mut AnnexAIopWindow,
        pending: &TuIopFacts,
        tu_index: u64,
    ) {
        window.distinct_xlayers.union_with(pending.distinct_xlayers);
        if let Some((num_streams, offset)) = pending.msdo {
            window.msdo_num_streams = Some(window.msdo_num_streams.unwrap_or(0).max(num_streams));
            window.anchor_offset = offset;
        }
        if let Some(profile) = pending.msdo_profile_idc {
            window.msdo_profile_idc = Some(profile);
        }
        window.local_lcr_present |= pending.local_lcr_present;
        if let Some(count) = pending.activated_global_count {
            window.activated_global_count =
                Some(window.activated_global_count.unwrap_or(0).max(count));
        }
        window.max_embedded_layers = window.max_embedded_layers.max(pending.max_embedded_layers);
        if let Some(offset) = pending.anchor_offset {
            window.anchor_offset = offset;
        }
        window.iop = match (window.iop, pending.iop) {
            (None, p) => p,
            (w, None) => w,
            (Some(AnnexAIopState::Single(a)), Some(AnnexAIopState::Single(b))) if a == b => {
                Some(AnnexAIopState::Single(a))
            }
            _ => Some(AnnexAIopState::Mixed),
        };
        if pending.has_clk {
            window.cvs_start_tu.get_or_insert(tu_index);
        }
    }
}

pub(super) fn annex_a_extended_layers(window: &AnnexAIopWindow) -> u32 {
    if let Some(num_streams) = window.msdo_num_streams {
        return num_streams;
    }
    if let Some(count) = window.activated_global_count {
        return count;
    }
    (window.distinct_xlayers.len() as u32).max(1)
}

pub(super) fn annex_a_iop_error(
    rule_id: &'static str,
    offset: ByteOffset,
    message: String,
) -> Diagnostic {
    Diagnostic::error(rule_id, message)
        .with_spec_section("A.2")
        .with_byte_offset(offset)
}

impl ValidatorContext {
    pub(super) fn note_annex_a_iop_activation(
        &mut self,
        xlayer: ExtendedLayerId,
        activation_offset: ByteOffset,
        options: &ValidationOptions,
    ) {
        if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            return;
        }
        if !self.frame_confirmed_xlayers.contains(xlayer) {
            return;
        }
        let Some((seq_header_id, general)) = self.active_general_for(xlayer) else {
            return;
        };
        let offset = self
            .hls
            .sequence(xlayer, seq_header_id)
            .and_then(|stored| stored.offset)
            .unwrap_or(activation_offset);
        let activated_global_count = self
            .lcr_associations
            .get(&(xlayer, seq_header_id))
            .filter(|a| a.lcr_is_global)
            .and_then(|a| a.global_record.as_ref())
            .map(|record| (record.info.xlayer_map & 0x7FFF_FFFF).count_ones());
        self.annex_a_iop.note_activation(
            general.seq_profile_idc.get(),
            u32::from(general.seq_max_mlayer_count.get()),
            activated_global_count,
            offset,
        );
    }

    pub(super) fn commit_annex_a_iop_pending(
        &mut self,
        completed_tu_index: u64,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if self.annex_a_iop.pending_starts_new_cvs(completed_tu_index) {
            self.flush_annex_a_iop_window(options, report);
        }
        let pending = std::mem::take(&mut self.annex_a_iop.pending);
        let window = self
            .annex_a_iop
            .window
            .get_or_insert_with(AnnexAIopWindow::default);
        AnnexAIopTracker::merge_pending_into(window, &pending, completed_tu_index);
    }

    pub(super) fn flush_annex_a_iop_window(
        &mut self,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let Some(window) = self.annex_a_iop.window.take() else {
            return;
        };
        if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            return;
        }
        Self::evaluate_annex_a_iop_window(&window, report);
    }

    pub(super) fn evaluate_annex_a_iop_window(
        window: &AnnexAIopWindow,
        report: &mut ValidationReport,
    ) {
        let iop = match window.msdo_profile_idc {
            Some(profile) => match interoperability_point(profile) {
                Some(iop) => iop,
                None => return,
            },
            None => match window.iop {
                Some(AnnexAIopState::Single(iop)) => iop,
                _ => return,
            },
        };
        let extended_layers = annex_a_extended_layers(window);
        let e = extended_layers > 1;
        let m = window.max_embedded_layers.max(1) > 1;
        let offset = window.anchor_offset;
        let global_lcr = window.activated_global_count.is_some();
        Self::emit_iop_layer_budget(
            iop,
            extended_layers,
            window.max_embedded_layers.max(1),
            e,
            m,
            offset,
            report,
        );
        match iop {
            InteroperabilityPoint::Iop0 => {
                Self::emit_iop_msdo_presence(e, window, extended_layers, offset, report);
            }
            InteroperabilityPoint::Iop1 => {
                if !m {
                    Self::emit_iop_msdo_presence(e, window, extended_layers, offset, report);
                } else if !e {
                    Self::emit_iop1_local_lcr_required(window, offset, report);
                }
            }
            InteroperabilityPoint::Iop2 => {
                Self::evaluate_iop2(e, m, window, global_lcr, extended_layers, offset, report);
            }
        }
    }

    pub(super) fn emit_iop_layer_budget(
        iop: InteroperabilityPoint,
        extended_layers: u32,
        embedded_layers: u32,
        e: bool,
        m: bool,
        offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        let (max_extended, max_embedded, combination_allowed) = match iop {
            InteroperabilityPoint::Iop0 => (4, 1, false),
            InteroperabilityPoint::Iop1 => (4, 2, false),
            InteroperabilityPoint::Iop2 => (4, 3, true),
        };
        let mut violations = Vec::new();
        if extended_layers > max_extended {
            violations.push(format!(
                "{extended_layers} extended layers exceed the maximum {max_extended}"
            ));
        }
        if embedded_layers > max_embedded {
            violations.push(format!(
                "{embedded_layers} embedded layers exceed the maximum {max_embedded}"
            ));
        }
        if e && m && !combination_allowed {
            violations.push(
                "more than one extended layer and more than one embedded layer (the \
                 Extended-and-Embedded combination is not permitted)"
                    .to_owned(),
            );
        }
        if !violations.is_empty() {
            report.push(annex_a_iop_error(
                "annex-a/layer-budget-exceeds-iop",
                offset,
                format!(
                    "Annex A Table A.3: interoperability point {} layer budget exceeded: {}",
                    iop.value(),
                    violations.join("; ")
                ),
            ));
        }
    }

    pub(super) fn emit_iop_msdo_presence(
        e: bool,
        window: &AnnexAIopWindow,
        extended_layers: u32,
        offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        if e && window.msdo_num_streams.is_none() {
            report.push(annex_a_iop_error(
                "annex-a/msdo-required-for-iop",
                offset,
                format!(
                    "Annex A Table A.4: the coded video sequence has more than one extended \
                         layer ({extended_layers}) but contains no OBU_MSDO, which the activated \
                         profile's interoperability point requires"
                ),
            ));
        }
    }

    pub(super) fn evaluate_iop2(
        e: bool,
        m: bool,
        window: &AnnexAIopWindow,
        global_lcr: bool,
        extended_layers: u32,
        offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        match (e, m) {
            (false, false) => {}
            (true, false) => {
                if window.msdo_num_streams.is_none() && !global_lcr {
                    report.push(annex_a_iop_error(
                        "annex-a/msdo-required-for-iop",
                        offset,
                        format!(
                            "Annex A Table A.4: interoperability point 2 with more than one \
                             extended layer ({extended_layers}) requires an OBU_MSDO or an \
                             activated global OBU_LAYER_CONFIGURATION_RECORD, but neither is \
                             present in the coded video sequence"
                        ),
                    ));
                }
            }
            (false, true) => {
                if !global_lcr && !window.local_lcr_present {
                    report.push(annex_a_iop_error(
                        "annex-a/lcr-required-for-iop",
                        offset,
                        "Annex A Table A.4: interoperability point 2 with more than one embedded \
                         layer requires a local or activated global \
                         OBU_LAYER_CONFIGURATION_RECORD, but none is present in the coded video \
                         sequence"
                            .to_owned(),
                    ));
                }
            }
            (true, true) => {
                let satisfied =
                    (window.msdo_num_streams.is_some() && window.local_lcr_present) || global_lcr;
                if !satisfied {
                    report.push(annex_a_iop_error(
                        "annex-a/lcr-required-for-iop",
                        offset,
                        "Annex A Table A.4: interoperability point 2 with more than one extended \
                         layer and more than one embedded layer requires either an OBU_MSDO plus a \
                         local OBU_LAYER_CONFIGURATION_RECORD, or an activated global \
                         OBU_LAYER_CONFIGURATION_RECORD, but neither combination is present in the \
                         coded video sequence"
                            .to_owned(),
                    ));
                }
            }
        }
    }

    pub(super) fn emit_iop1_local_lcr_required(
        window: &AnnexAIopWindow,
        offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        if !window.local_lcr_present {
            report.push(annex_a_iop_error(
                "annex-a/lcr-required-for-iop",
                offset,
                "Annex A Table A.4: interoperability point 1 with more than one embedded layer \
                 requires a local OBU_LAYER_CONFIGURATION_RECORD, but none is present in the coded \
                 video sequence"
                    .to_owned(),
            ));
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
        let size = frame.and_then(|frame| frame.frame_size);
        let level = sequence.general.seq_level_idx.get();
        let Some(native) = level_limits(level) else {
            return;
        };
        let layer = obu.header.extended_layer_id;
        let has_msdo = self.latest.is_some();
        let allocated = self
            .latest
            .as_ref()
            .and_then(|msdo| msdo.frame_level_limits(level, layer))
            .unwrap_or(native);
        let mut check = |kind: Limit, value: u64, max: u64, scaled: u64| {
            if value > scaled {
                self.record_excess(kind, value, (max, scaled), level, obu, report);
            }
        };

        if let Some(size) = size {
            check(
                Limit::Width,
                u64::from(size.width),
                u64::from(native.max_width),
                u64::from(allocated.max_width),
            );
            check(
                Limit::Height,
                u64::from(size.height),
                u64::from(native.max_height),
                u64::from(allocated.max_height),
            );
            check(
                Limit::Area,
                u64::from(size.width) * u64::from(size.height),
                native.max_pic_size,
                allocated.max_pic_size,
            );
        }
        if let Some(tiles) = frame.and_then(|core| core.tile_info.as_ref()) {
            let cols = u64::from(tiles.tile_cols);
            check(
                Limit::Tiles,
                cols * u64::from(tiles.tile_rows),
                u64::from(native.max_tiles),
                u64::from(allocated.max_tiles),
            );
            check(
                Limit::TileCols,
                cols,
                u64::from(native.max_tile_cols),
                u64::from(allocated.max_tile_cols),
            );
            // TODO(spec: AV2-A-LEVELS-TIERS): check the Annex A.4 per-tile width and area limits.
        }
        let native_refs = native.excess_ref_frames(sequence, frame);
        let allocated_refs = if has_msdo {
            allocated.excess_ref_frames(sequence, frame)
        } else {
            native_refs
        };
        if let Some((count, _)) = native_refs.or(allocated_refs) {
            check(
                Limit::References,
                u64::from(count),
                u64::from(native_refs.map_or(count, |(_, max)| max)),
                u64::from(allocated_refs.map_or(count, |(_, max)| max)),
            );
        }
        if let Some(size) = size
            && (size.width < MIN_FRAME_DIMENSION || size.height < MIN_FRAME_DIMENSION)
        {
            report.err("annex-a/frame-size-below-minimum", "A.4", obu.offset, format!(
                "FrameWidth {} / FrameHeight {} must both be at least {MIN_FRAME_DIMENSION} for seq_level_idx {level}",
                size.width, size.height
            ));
        }
    }

    #[cold]
    fn record_excess(
        &mut self,
        kind: Limit,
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
            let mask = 1 << kind as u8;
            if *seen & mask != 0 {
                return;
            }
            *seen |= mask;
            (&mut self.pending, scaled, "MSDO allocation")
        };
        output.push(kind.diagnostic(value, bound, source, level, obu));
    }
}

#[derive(Clone, Copy)]
enum Limit {
    Width,
    Height,
    Area,
    Tiles,
    TileCols,
    References,
}

impl Limit {
    #[cold]
    fn diagnostic(
        self,
        value: u64,
        bound: u64,
        source: &str,
        level: u8,
        obu: &ObuEnvelope<'_>,
    ) -> Diagnostic {
        let (metric, name, rule) = match self {
            Self::Width => ("FrameWidth", "MaxHSize", "annex-a/frame-size-exceeds-level"),
            Self::Height => (
                "FrameHeight",
                "MaxVSize",
                "annex-a/frame-size-exceeds-level",
            ),
            Self::Area => (
                "FrameWidth * FrameHeight",
                "MaxPicSize",
                "annex-a/frame-size-exceeds-level",
            ),
            Self::Tiles => ("NumTiles", "MaxTiles", "annex-a/tile-count-exceeds-level"),
            Self::TileCols => (
                "TileCols",
                "MaxTileCols",
                "annex-a/tile-count-exceeds-level",
            ),
            Self::References => (
                "NumRefFrames",
                "MaxLevelRefFrames",
                "annex-a/reference-count-exceeds-level",
            ),
        };
        Diagnostic::error(rule, format!(
            "{metric} {value} exceeds {name} {bound} under the {source} for extended layer {} (seq_level_idx {level})",
            obu.header.extended_layer_id.get()
        )).with_spec_section("A.4").with_byte_offset(obu.offset)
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

pub(super) enum HlsResolution {
    Parsed,
    ExternalDeclaration,
    Unavailable,
}

impl HlsAvailabilityStore {
    pub(super) fn layer(&self, xlayer: ExtendedLayerId) -> Option<&LayerHls> {
        self.layers[usize::from(xlayer.get())].as_deref()
    }

    pub(super) fn layer_mut(&mut self, xlayer: ExtendedLayerId) -> &mut LayerHls {
        self.layers[usize::from(xlayer.get())].get_or_insert_default()
    }

    pub(super) fn sequence(
        &self,
        xlayer: ExtendedLayerId,
        id: SequenceHeaderId,
    ) -> Option<&StoredSequenceHeader> {
        self.layer(xlayer)?.sequences[usize::from(id.get())].as_deref()
    }

    pub(super) fn sequence_header(
        &self,
        xlayer: ExtendedLayerId,
        id: SequenceHeaderId,
    ) -> Option<&SequenceHeader> {
        self.sequence(xlayer, id).map(|stored| &stored.header)
    }

    pub(super) fn resolve_sequence_header(
        &self,
        xlayer: ExtendedLayerId,
        id: u32,
        options: &ValidationOptions,
    ) -> HlsResolution {
        if SequenceHeaderId::try_new(id)
            .and_then(|id| self.sequence(xlayer, id))
            .is_some()
        {
            return HlsResolution::Parsed;
        }
        if let ExternalHlsMode::Provided(set) = &options.external_hls
            && set.has_sequence_header(id)
        {
            return HlsResolution::ExternalDeclaration;
        }
        HlsResolution::Unavailable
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
        xlayer: ExtendedLayerId,
        id: MfhId,
    ) -> Option<&MultiFrameHeaderRecord> {
        self.layer(xlayer)?.mfh.get(id)
    }

    pub(super) fn frame_mfh_record(
        &self,
        xlayer: ExtendedLayerId,
        mfh_id: MfhId,
        sequence_id: SequenceHeaderId,
    ) -> Option<&MultiFrameHeaderRecord> {
        self.multi_frame_header(xlayer, mfh_id)
            .filter(|record| record.mfh_seq_header_id == sequence_id)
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

    pub(super) fn record_local_lcr(
        &mut self,
        xlayer: ExtendedLayerId,
        local_id: u8,
        global_id: u8,
    ) {
        self.local_lcr_parents.insert((xlayer, local_id), global_id);
    }

    pub(super) fn has_local_lcr(&self, xlayer: ExtendedLayerId, local_id: u8) -> bool {
        self.local_lcr_parents.contains_key(&(xlayer, local_id))
    }

    pub(super) fn clear_global_lcr_details(&mut self, global_id: u8) {
        self.global_lcr_details
            .retain(|(id, _), _| *id != global_id);
    }

    pub(super) fn clear_local_lcr_details(&mut self, xlayer: ExtendedLayerId, local_id: u8) {
        self.local_lcr_details.remove(&(xlayer, local_id));
    }

    pub(super) fn record_local_atlas(&mut self, xlayer: ExtendedLayerId, atlas_id: u8) {
        if atlas_id < 8 {
            self.local_atlases[usize::from(xlayer.get())] |= 1u8 << atlas_id;
        }
    }

    pub(super) fn has_local_atlas(&self, xlayer: ExtendedLayerId, atlas_id: u8) -> bool {
        atlas_id < 8 && (self.local_atlases[usize::from(xlayer.get())] & (1u8 << atlas_id)) != 0
    }
}

pub(super) fn external_declares_sequence_header(options: &ValidationOptions) -> bool {
    if let ExternalHlsMode::Provided(set) = &options.external_hls {
        set.declares_any_sequence_header()
    } else {
        false
    }
}

pub(super) fn external_hls_disabled_advisory(
    seq_header_id: u32,
    obu: &ObuEnvelope<'_>,
) -> Diagnostic {
    Diagnostic::warning(
        "hls/external-hls-disabled",
        format!(
            "sequence header {seq_header_id} is not available in-band and external HLS is \
             disabled; supply it via ValidationOptions if it is provided through external means"
        ),
    )
    .with_spec_section("7.3.8.1")
    .with_byte_offset(obu.offset)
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
        match self
            .hls
            .resolve_sequence_header(obu.header.extended_layer_id, id, options)
        {
            HlsResolution::Parsed | HlsResolution::ExternalDeclaration => {}
            HlsResolution::Unavailable => {
                let external_note = if matches!(options.external_hls, ExternalHlsMode::Disabled) {
                    " (external HLS is disabled)"
                } else {
                    " in-band or through the supplied external HLS"
                };
                report.err(
                    "mfh/sequence-header-unavailable",
                    "7.3.8.6",
                    obu.offset,
                    format!(
                        "multi-frame header references mfh_seq_header_id {id}, but no sequence \
                             header with that id is available{external_note}"
                    ),
                );
                if matches!(options.external_hls, ExternalHlsMode::Disabled) {
                    report.push(external_hls_disabled_advisory(id, obu));
                }
            }
        }

        if !tail_ok {
            return;
        }

        if let Some(mfh_id) = self.hls.save_multi_frame_header(obu, mfh) {
            let mfh_id_value = mfh_id.get();
            self.rap_replay.note_resend(
                RapHlsKey::MultiFrameHeader(obu.header.extended_layer_id, mfh_id_value),
                obu.header.extended_layer_id,
            );
            if matches!(
                self.hls
                    .resolve_sequence_header(obu.header.extended_layer_id, id, options),
                HlsResolution::Parsed
            ) {
                self.note_rap_reference(
                    RapHlsKey::SequenceHeader(obu.header.extended_layer_id, id),
                    obu.header.extended_layer_id,
                    obu.offset,
                );
            }
        }
    }

    pub(super) fn observe_atlas_segment(&mut self, obu: &ObuEnvelope<'_>, atlas_segment_id: u8) {
        let xlayer = obu.header.extended_layer_id;
        if !xlayer.is_global() {
            self.hls.record_local_atlas(xlayer, atlas_segment_id);
            self.rap_replay.note_resend(
                RapHlsKey::Atlas {
                    xlayer: xlayer.get(),
                    id: atlas_segment_id,
                },
                xlayer,
            );
        }
    }
}

pub(crate) fn parse_external_hls(bytes: &[u8]) -> Result<ExternalHlsObjects, ExternalHlsError> {
    if bytes.is_empty() {
        return Err(ExternalHlsError::Empty);
    }
    let mut sequences = BTreeMap::new();
    let mut operating_points = BTreeMap::new();
    let mut cursor = AnnexBObuCursor::new(bytes, ByteOffset::new(0));
    let context = ValidatorContext::default();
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
                check_snapshot_report(report)?;
                let key = (xlayer, sequence.general.seq_header_id);
                let definition = ExternalSequenceHeader {
                    header: sequence,
                    fingerprint: payload_fingerprint(obu.payload),
                };
                if sequences.insert(key, definition).is_some() {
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
                if ops.payloads.iter().any(|payload| {
                    payload
                        .xlayer_entries
                        .iter()
                        .any(|entry| matches!(entry.mlayer, OpsMlayerSource::Inherited { .. }))
                }) {
                    return Err(ExternalHlsError::Unsupported {
                        offset,
                        reason: "Supply operating points without inherited layer configuration.",
                    });
                }
                context.check_operating_point_set_semantics(&obu, &ops, &mut report);
                check_ops_level_tier_value_space(&obu, &ops, &mut report);
                check_snapshot_report(report)?;
                if operating_points.insert((xlayer, ops.ops_id), ops).is_some() {
                    return Err(ExternalHlsError::Duplicate { offset });
                }
            }
            ParsedObuPayload::SequenceHeader(
                Ok(crate::checks::ParsedSequenceHeader {
                    tail: Some(Err(error)),
                    ..
                })
                | Err(error),
            )
            | ParsedObuPayload::OperatingPointSet(Ok((_, Err(error))) | Err(error)) => {
                return Err(ExternalHlsError::from(error));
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

fn check_snapshot_report(report: ValidationReport) -> Result<(), ExternalHlsError> {
    if let Some(error) = report
        .diagnostics
        .into_iter()
        .find(|d| d.severity == crate::Severity::Error)
    {
        return Err(ExternalHlsError::InvalidObject(Box::new(error)));
    }
    Ok(())
}

impl ValidatorContext {
    pub(crate) fn with_options(options: &ValidationOptions) -> Self {
        let mut context = Self::default();
        let ExternalHlsMode::Objects(objects) = &options.external_hls else {
            return context;
        };

        for (&(xlayer, id), header) in &objects.sequences {
            context.hls.layer_mut(xlayer).sequences[usize::from(id.get())] =
                Some(Box::new(StoredSequenceHeader {
                    header: header.header.as_ref().clone(),
                    offset: None,
                    fingerprint: header.fingerprint,
                }));
        }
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
