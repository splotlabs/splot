// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Temporal-unit ordering, CVS boundaries, and RAP replay checks.

use super::*;

#[derive(Debug, Default)]
pub(super) struct TemporalUnitState {
    pub(super) phase: TemporalUnitPhase,
    pub(super) current_coded_xlayer: Option<ExtendedLayerId>,
    pub(super) reported_missing_delimiter: bool,
    pub(super) saw_obu_since_delimiter: bool,
    delimiter_offset: Option<ByteOffset>,
    pub(super) saw_global_suffix_metadata: bool,
    pub(super) coded_frame_started_xlayer: XLayerSet,
}

impl TemporalUnitState {
    pub(super) fn observe_obu(&mut self, obu: &ObuEnvelope<'_>, report: &mut ValidationReport) {
        if obu.header.obu_type.is_reserved() {
            return;
        }

        if obu.header.obu_type == ObuType::TemporalDelimiter {
            if obu.header.extended_layer_id.is_global() {
                if !matches!(self.phase, TemporalUnitPhase::AwaitingDelimiter)
                    && !self.saw_obu_since_delimiter
                {
                    report.push(ordering_error(
                        "obu-order/duplicate-temporal-delimiter",
                        obu,
                        "a temporal unit must start with exactly one global \
                         OBU_TEMPORAL_DELIMITER; found a second delimiter with no \
                         intervening OBU"
                            .to_owned(),
                    ));
                } else {
                    self.finish(report);
                }
                self.start_temporal_unit();
                self.delimiter_offset = Some(obu.offset);
            } else if matches!(self.phase, TemporalUnitPhase::AwaitingDelimiter) {
                self.report_missing_delimiter_once(obu, report);
            }
            return;
        }

        if matches!(self.phase, TemporalUnitPhase::AwaitingDelimiter) {
            self.report_missing_delimiter_once(obu, report);
        }
        self.saw_obu_since_delimiter = true;

        if is_padding_obu(obu) {
            self.observe_padding(obu, report);
        } else if is_metadata_obu(obu) {
            self.observe_metadata(obu, report);
        } else if is_global_hls_prefix_obu(obu) {
            self.observe_global_hls_prefix(obu, report);
        } else if is_coded_extended_layer_obu(obu) {
            self.observe_coded_extended_layer_obu(obu, report);
        }
    }

    pub(super) fn finish(&self, report: &mut ValidationReport) {
        let (TemporalUnitPhase::GlobalPrefix, Some(offset)) = (self.phase, self.delimiter_offset)
        else {
            return;
        };
        report.err(
            "obu-order/temporal-unit-without-coded-layer",
            "7.3.1",
            offset,
            "a temporal unit must contain at least one coded output frame unit; this \
                 one ends without a coded extended layer unit (the stream may be truncated)",
        );
    }

    pub(super) fn observe_metadata(
        &mut self,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        if obu.header.extended_layer_id.is_global() {
            match metadata_is_suffix(obu) {
                Some(false) => self.observe_global_hls_prefix(obu, report),
                Some(true) => self.saw_global_suffix_metadata = true,
                None => {}
            }
        } else {
            self.observe_coded_extended_layer_obu(obu, report);
        }
    }

    pub(super) fn start_temporal_unit(&mut self) {
        self.phase = TemporalUnitPhase::GlobalPrefix;
        self.current_coded_xlayer = None;
        self.reported_missing_delimiter = false;
        self.saw_obu_since_delimiter = false;
        self.saw_global_suffix_metadata = false;
        self.coded_frame_started_xlayer.clear();
    }

    pub(super) fn report_missing_delimiter_once(
        &mut self,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        if self.reported_missing_delimiter {
            return;
        }
        self.reported_missing_delimiter = true;
        report.push(ordering_error(
            "obu-order/temporal-unit-missing-delimiter",
            obu,
            format!(
                "{} appears before a global OBU_TEMPORAL_DELIMITER starts the temporal unit",
                obu.header.obu_type.spec_name()
            ),
        ));
    }

    pub(super) fn observe_padding(&self, obu: &ObuEnvelope<'_>, report: &mut ValidationReport) {
        if obu.header.extended_layer_id.is_global() {
            return;
        }

        let inside_current_coded_layer = matches!(self.phase, TemporalUnitPhase::CodedLayers)
            && self.current_coded_xlayer == Some(obu.header.extended_layer_id);
        if !inside_current_coded_layer {
            report.push(ordering_error(
                "obu-order/padding-non-global-outside-coded-layer",
                obu,
                format!(
                    "OBU_PADDING outside a coded extended layer unit must use \
                     obu_xlayer_id == GLOBAL_XLAYER_ID, found {}",
                    obu.header.extended_layer_id.get()
                ),
            ));
        }
    }

    pub(super) fn observe_global_hls_prefix(
        &self,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        if self.saw_global_suffix_metadata {
            report.push(ordering_error(
                "obu-order/global-hls-after-metadata-suffix",
                obu,
                format!(
                    "{} with GLOBAL_XLAYER_ID appears after a global suffix metadata OBU \
                     (metadata_is_suffix == 1); the global HLS prefix region must precede the \
                     coded extended layer units and their suffix metadata",
                    obu.header.obu_type.spec_name()
                ),
            ));
            return;
        }
        if matches!(self.phase, TemporalUnitPhase::CodedLayers) {
            report.push(ordering_error(
                "obu-order/global-hls-after-coded-layer",
                obu,
                format!(
                    "{} with GLOBAL_XLAYER_ID appears after a coded extended layer unit",
                    obu.header.obu_type.spec_name()
                ),
            ));
        }
    }

    pub(super) fn observe_coded_extended_layer_obu(
        &mut self,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        let xlayer = obu.header.extended_layer_id;
        match self.current_coded_xlayer {
            Some(current) if xlayer < current => {
                report.push(ordering_error(
                    "obu-order/xlayer-order-not-ascending",
                    obu,
                    format!(
                        "coded extended layer units must appear in ascending obu_xlayer_id order \
                         within a temporal unit (found {} after {})",
                        xlayer.get(),
                        current.get()
                    ),
                ));
            }
            Some(current) if xlayer == current => {}
            _ => {
                self.current_coded_xlayer = Some(xlayer);
            }
        }
        self.phase = TemporalUnitPhase::CodedLayers;

        let is_hls_header = matches!(
            obu.header.obu_type,
            ObuType::LayerConfigurationRecord
                | ObuType::OperatingPointSet
                | ObuType::AtlasSegment
                | ObuType::SequenceHeader
        );
        if is_hls_header {
            if self.coded_frame_started_xlayer.contains(xlayer) {
                report.push(
                    ordering_error(
                        "obu-order/non-global-hls-before-coded-layer",
                        obu,
                        format!(
                            "{} for obu_xlayer_id {} appears after the coded frame region of its \
                             coded extended layer unit has begun; the HLS header OBUs (LCR / OPS / \
                             atlas / sequence header) must precede the coded frame units",
                            obu.header.obu_type.spec_name(),
                            xlayer.get()
                        ),
                    )
                    .with_spec_section("7.3.6"),
                );
            }
        } else {
            self.coded_frame_started_xlayer.insert(xlayer);
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum TemporalUnitPhase {
    #[default]
    AwaitingDelimiter,
    GlobalPrefix,
    CodedLayers,
}

pub(super) fn sequence_header_can_activate(obu: &ObuEnvelope<'_>) -> bool {
    !obu.header.extended_layer_id.is_global()
        && obu.header.temporal_layer_id.get() == 0
        && obu.header.embedded_layer_id.get() == 0
}

pub(super) fn requires_active_sequence(obu: &ObuEnvelope<'_>) -> bool {
    !obu.header.extended_layer_id.is_global()
        && !matches!(
            obu.header.obu_type,
            ObuType::Reserved0
                | ObuType::Reserved(_)
                | ObuType::SequenceHeader
                | ObuType::TemporalDelimiter
                | ObuType::LayerConfigurationRecord
                | ObuType::OperatingPointSet
                | ObuType::AtlasSegment
        )
}

pub(super) fn is_padding_obu(obu: &ObuEnvelope<'_>) -> bool {
    obu.header.obu_type == ObuType::Padding
}

pub(super) fn is_metadata_obu(obu: &ObuEnvelope<'_>) -> bool {
    matches!(
        obu.header.obu_type,
        ObuType::MetadataShort | ObuType::MetadataGroup
    )
}

pub(super) fn metadata_is_suffix(obu: &ObuEnvelope<'_>) -> Option<bool> {
    obu.payload.first().map(|&byte| (byte & 0x80) != 0)
}

pub(super) fn is_global_hls_prefix_obu(obu: &ObuEnvelope<'_>) -> bool {
    // TODO(spec: AV2-7.3-OBU-ORDERING): diagnose global BRT ordering once § 7.3.8 state exists.
    obu.header.extended_layer_id.is_global()
        && matches!(
            obu.header.obu_type,
            ObuType::Msdo
                | ObuType::LayerConfigurationRecord
                | ObuType::OperatingPointSet
                | ObuType::AtlasSegment
        )
}

pub(super) fn is_coded_extended_layer_obu(obu: &ObuEnvelope<'_>) -> bool {
    !obu.header.extended_layer_id.is_global()
        && !matches!(
            obu.header.obu_type,
            ObuType::TemporalDelimiter
                | ObuType::Padding
                | ObuType::Reserved0
                | ObuType::Reserved(_)
        )
}

pub(super) fn sequence_state_error(
    rule_id: &'static str,
    spec_section: &'static str,
    obu: &ObuEnvelope<'_>,
    bit_offset: Option<BitOffset>,
    message: String,
) -> Diagnostic {
    let mut diagnostic = Diagnostic::error(rule_id, message)
        .with_spec_section(spec_section)
        .with_byte_offset(obu.offset);
    if let Some(bit_offset) = bit_offset {
        diagnostic = diagnostic.with_bit_offset(bit_offset);
    }
    diagnostic
}

pub(super) fn ordering_error(
    rule_id: &'static str,
    obu: &ObuEnvelope<'_>,
    message: String,
) -> Diagnostic {
    Diagnostic::error(rule_id, message)
        .with_spec_section("7.3.7")
        .with_byte_offset(obu.offset)
}

#[derive(Debug, Default)]
pub(super) struct CvsTracker {
    pub(super) tu_index: u64,
    pub(super) cvs_started_in_tu: [Option<u64>; 32],
    pub(super) cvs_generation: u64,
    pub(super) cvs_generation_for: [u64; 32],
    pub(super) pending_cross_tu: Vec<PendingCrossTu>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingPolarity {
    CvsScoped,
    PreCvs,
}

#[derive(Debug)]
pub(super) struct PendingCrossTu {
    pub(super) xlayer: ExtendedLayerId,
    pub(super) polarity: PendingPolarity,
    pub(super) primary: Diagnostic,
    pub(super) on_drop: Option<Diagnostic>,
}

impl CvsTracker {
    pub(super) fn start_cvs(&mut self, xlayer: ExtendedLayerId, report: &mut ValidationReport) {
        let idx = usize::from(xlayer.get());
        if self.cvs_started_in_tu[idx] != Some(self.tu_index) {
            self.cvs_generation += 1;
            self.cvs_generation_for[idx] = self.cvs_generation;
        }
        self.cvs_started_in_tu[idx] = Some(self.tu_index);
        for entry in self
            .pending_cross_tu
            .extract_if(.., |entry| entry.xlayer == xlayer)
        {
            match entry.polarity {
                PendingPolarity::CvsScoped => {
                    if let Some(replacement) = entry.on_drop {
                        report.push(replacement);
                    }
                }
                PendingPolarity::PreCvs => report.push(entry.primary),
            }
        }
    }

    pub(super) fn cvs_epoch(&self, xlayer: ExtendedLayerId) -> Option<u64> {
        self.cvs_started_in_tu[usize::from(xlayer.get())]
    }

    pub(super) fn cvs_generation_epoch(&self, xlayer: ExtendedLayerId) -> u64 {
        if xlayer.is_global() {
            self.cvs_generation
        } else {
            self.cvs_generation_for[usize::from(xlayer.get())]
        }
    }

    pub(super) fn cvs_started(&self, xlayer: ExtendedLayerId) -> bool {
        self.cvs_generation_epoch(xlayer) > 0
    }

    pub(super) fn defer_or_emit(
        &mut self,
        xlayer: ExtendedLayerId,
        record_tu: u64,
        diagnostic: Diagnostic,
        report: &mut ValidationReport,
    ) {
        self.defer_or_emit_with_replacement(xlayer, record_tu, diagnostic, None, report);
    }

    pub(super) fn defer_or_emit_with_replacement(
        &mut self,
        xlayer: ExtendedLayerId,
        record_tu: u64,
        diagnostic: Diagnostic,
        on_drop: Option<Diagnostic>,
        report: &mut ValidationReport,
    ) {
        if record_tu == self.tu_index {
            report.push(diagnostic);
        } else {
            self.pending_cross_tu.push(PendingCrossTu {
                xlayer,
                polarity: PendingPolarity::CvsScoped,
                primary: diagnostic,
                on_drop,
            });
        }
    }

    pub(super) fn defer_pre_cvs(&mut self, xlayer: ExtendedLayerId, diagnostic: Diagnostic) {
        debug_assert!(
            !xlayer.is_global(),
            "PreCvs deferral is for concrete extended layers only",
        );
        if xlayer.is_global() {
            return;
        }
        self.pending_cross_tu.push(PendingCrossTu {
            xlayer,
            polarity: PendingPolarity::PreCvs,
            primary: diagnostic,
            on_drop: None,
        });
    }

    pub(super) fn flush_completed_tu(&mut self, report: &mut ValidationReport) {
        if self.pending_cross_tu.is_empty() {
            return;
        }
        let tu_index = self.tu_index;
        let any_started_this_tu = self.cvs_started_in_tu.contains(&Some(tu_index));
        for entry in std::mem::take(&mut self.pending_cross_tu) {
            match entry.polarity {
                PendingPolarity::CvsScoped => {
                    let started_this_tu = if entry.xlayer.is_global() {
                        any_started_this_tu
                    } else {
                        self.cvs_started_in_tu[usize::from(entry.xlayer.get())] == Some(tu_index)
                    };
                    if started_this_tu {
                        if let Some(replacement) = entry.on_drop {
                            report.push(replacement);
                        }
                    } else {
                        report.push(entry.primary);
                    }
                }
                PendingPolarity::PreCvs => {}
            }
        }
    }

    pub(super) fn advance_temporal_unit(&mut self, report: &mut ValidationReport) {
        self.flush_completed_tu(report);
        self.tu_index += 1;
    }

    pub(super) fn drop_pending_for_rules(&mut self, xlayer: ExtendedLayerId, rule_ids: &[&str]) {
        self.pending_cross_tu.retain(|entry| {
            !((entry.xlayer == xlayer || entry.xlayer.is_global())
                && rule_ids.contains(&entry.primary.rule_id.as_str()))
        });
    }
}

impl ValidatorContext {
    pub(super) fn observe_cvs_boundary_events(
        &mut self,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if obu.header.obu_type == ObuType::TemporalDelimiter
            && obu.header.extended_layer_id.is_global()
        {
            let completed_tu_index = self.cvs.tu_index;
            self.cvs.advance_temporal_unit(report);
            self.drop_pending_timecode_inference();
            let cmvs_window_before_completion = self.cmvs.current_cmvs_start_tu_index();
            self.cmvs
                .complete_temporal_unit(completed_tu_index, |d| report.push(d));
            self.resolve_deferred_doh_constraint(options, report);
            self.resolve_deferred_lcr_msdo_agreement(options, report);
            self.resolve_deferred_cmvs_boundary(options, report);
            self.resolve_global_lcr_group_agreement(completed_tu_index, options, report);
            self.commit_annex_a_iop_pending(completed_tu_index, options, report);
            self.complete_msdo_temporal_unit(report);
            self.complete_rap_replay_tu(completed_tu_index, options, report);
            self.frames_seen_in_tu.clear();
            self.frame_unit.reset_temporal_unit(report);
            self.clear_frame_header_copy_records();
            self.celu.set_doh_flag_active(
                self.doh_constraint_flag_active_for_completed_tu(cmvs_window_before_completion),
            );
            self.celu.reset_temporal_unit(report);
            self.resolve_ci_first_celu_for_tu(completed_tu_index, options, report);
            self.distinct_mlayer.advance_temporal_unit();
        } else if obu.header.obu_type == ObuType::ClosedLoopKey {
            self.start_cvs_for_xlayer(obu.header.extended_layer_id, report);
            self.observe_ci_rap(obu.header.extended_layer_id);
            self.repair_post_rap_ci_pairings(obu.header.extended_layer_id, report);
            self.cmvs.note_clk();
            self.annex_a_iop.note_clk();
            self.msdo_identity.note_random_access_point();
            self.rap_replay
                .note_random_access_point(obu.header.extended_layer_id);
        } else if obu.header.obu_type == ObuType::OpenLoopKey {
            self.observe_ci_rap(obu.header.extended_layer_id);
            self.repair_post_rap_ci_pairings(obu.header.extended_layer_id, report);
            self.msdo_identity.note_random_access_point();
            self.rap_replay
                .note_random_access_point(obu.header.extended_layer_id);
        } else if obu.header.obu_type == ObuType::RasFrame {
            self.msdo_identity.note_random_access_point();
            self.rap_replay
                .note_random_access_point(obu.header.extended_layer_id);
        }
    }

    pub(super) fn start_cvs_for_xlayer(
        &mut self,
        xlayer: ExtendedLayerId,
        report: &mut ValidationReport,
    ) {
        self.cvs.start_cvs(xlayer, report);
        let tu_index = self.cvs.tu_index;
        let ci_state = self.ci_first_celu[usize::from(xlayer.get())].get_or_insert_default();
        if ci_state.first_celu_tu != Some(tu_index) {
            *ci_state = CiFirstCeluState {
                first_celu_tu: Some(tu_index),
                ..CiFirstCeluState::default()
            };
        }
        let migrated_epoch = self.cvs.cvs_generation_epoch(xlayer);
        for (key, baseline) in &mut self.ops_buffer_delay_sums {
            if key.xlayer == xlayer && baseline.tu_index == tu_index {
                baseline.scope.cvs_epoch = migrated_epoch;
            }
        }
        self.flush_scan_type_scope(xlayer, tu_index, report);
        if !xlayer.is_global() {
            self.flush_scan_type_scope(GLOBAL_XLAYER_ID, tu_index, report);
        }
        self.prune_timecode_scope(xlayer, tu_index);
        self.emit_pending_timecode_inference(xlayer, report);
        self.sequence_fingerprints
            .retain(|(x, _), &mut (_, record_tu)| {
                !(*x == xlayer || x.is_global()) || record_tu >= tu_index
            });
        self.content_interpretations.retain(|(x, _), record| {
            !(*x == xlayer || x.is_global()) || record.tu_index >= tu_index
        });
        self.hdr_baselines.retain(|record| {
            !record.association.touches_xlayer(xlayer) || record.tu_index >= tu_index
        });
        self.embedded_layer_first_picture_seen[usize::from(xlayer.get())] = [None; 8];
        self.distinct_mlayer.reset_cvs(xlayer, tu_index);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RapHlsKey {
    SequenceHeader(ExtendedLayerId, u32),
    MultiFrameHeader(ExtendedLayerId, u32),
    OperatingPointSet { xlayer: u8, ops_id: u8 },
    LayerConfigurationRecord { xlayer: u8, id: u8 },
    Atlas { xlayer: u8, id: u8 },
    FilmGrain { xlayer: ExtendedLayerId, slot: u8 },
    QmLevel { xlayer: ExtendedLayerId, level: u8 },
}

impl RapHlsKey {
    pub(super) fn family(self) -> &'static str {
        match self {
            Self::SequenceHeader(..) => "sequence header",
            Self::MultiFrameHeader(..) => "multi-frame header",
            Self::OperatingPointSet { .. } => "operating point set",
            Self::LayerConfigurationRecord { xlayer, .. } if xlayer == GLOBAL_XLAYER_ID.get() => {
                "global layer configuration record"
            }
            Self::LayerConfigurationRecord { .. } => "local layer configuration record",
            Self::Atlas { .. } => "local atlas segment",
            Self::FilmGrain { .. } => "film grain model",
            Self::QmLevel { .. } => "quantizer matrix level",
        }
    }

    pub(super) fn family_section(self) -> &'static str {
        match self {
            Self::SequenceHeader(..) => "7.3.8.6",
            Self::MultiFrameHeader(..) => "7.3.8.7",
            Self::OperatingPointSet { .. } => "7.3.8.5",
            Self::LayerConfigurationRecord { .. } => "7.3.8.3",
            Self::Atlas { .. } => "7.3.8.4",
            Self::FilmGrain { .. } => "7.3.8.8",
            Self::QmLevel { .. } => "7.3.8.9",
        }
    }

    pub(super) fn describe(self) -> String {
        match self {
            Self::SequenceHeader(xlayer, id) => {
                format!("seq_header_id {id} for obu_xlayer_id {}", xlayer.get())
            }
            Self::MultiFrameHeader(xlayer, id) => {
                format!("mfhId {id} for obu_xlayer_id {}", xlayer.get())
            }
            Self::OperatingPointSet { xlayer, ops_id } => {
                format!("ops_id {ops_id} for obu_xlayer_id {xlayer}")
            }
            Self::LayerConfigurationRecord { xlayer, id } if xlayer == GLOBAL_XLAYER_ID.get() => {
                format!("lcr_global_config_record_id {id}")
            }
            Self::LayerConfigurationRecord { xlayer, id } => {
                format!("lcr_local_id {id} for obu_xlayer_id {xlayer}")
            }
            Self::Atlas { xlayer, id } => {
                format!("atlas_segment_id {id} for obu_xlayer_id {xlayer}")
            }
            Self::FilmGrain { slot, .. } => format!("fgm_id {slot}"),
            Self::QmLevel { level, .. } => format!("custom quantizer matrix level {level}"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RapResendEvent {
    pub(super) tu: u64,
    pub(super) sending_xlayer: ExtendedLayerId,
    pub(super) tu_has_any_leading: bool,
}

#[derive(Debug, Clone)]
pub(super) struct RapPendingReference {
    pub(super) key: RapHlsKey,
    pub(super) governing_xlayer: ExtendedLayerId,
    pub(super) promoted_len: usize,
    pub(super) this_tu_resend_xlayers: XLayerSet,
    pub(super) offset: ByteOffset,
}

#[derive(Debug, Default)]
pub(super) struct RapReplayTracker {
    pub(super) resend_events: BTreeMap<RapHlsKey, Vec<RapResendEvent>>,
    pub(super) resent_this_tu: BTreeMap<RapHlsKey, XLayerSet>,
    pub(super) pending_this_tu: Vec<RapPendingReference>,
    pub(super) current_tu_rap_xlayers: XLayerSet,
    pub(super) current_tu_leading_xlayers: XLayerSet,
    pub(super) rap_history: [Option<BTreeMap<u64, bool>>; 32],
    pub(super) rap_history_any: BTreeMap<u64, bool>,
    pub(super) emitted: BTreeSet<(RapHlsKey, u64)>,
    governing_anchors_scratch: Vec<u64>,
}

impl RapReplayTracker {
    pub(super) fn note_resend(&mut self, key: RapHlsKey, xlayer: ExtendedLayerId) {
        self.resent_this_tu.entry(key).or_default().insert(xlayer);
    }

    pub(super) fn note_random_access_point(&mut self, xlayer: ExtendedLayerId) {
        self.current_tu_rap_xlayers.insert(xlayer);
    }

    pub(super) fn note_leading_frame(&mut self, xlayer: ExtendedLayerId) {
        self.current_tu_leading_xlayers.insert(xlayer);
    }

    pub(super) fn note_reference(
        &mut self,
        key: RapHlsKey,
        governing_xlayer: ExtendedLayerId,
        offset: ByteOffset,
    ) {
        let promoted_len = self.resend_events.get(&key).map_or(0, Vec::len);
        let this_tu_resend_xlayers = self.resent_this_tu.get(&key).copied().unwrap_or_default();
        self.pending_this_tu.push(RapPendingReference {
            key,
            governing_xlayer,
            promoted_len,
            this_tu_resend_xlayers,
            offset,
        });
    }

    pub(super) fn governing_rap_tus(
        &self,
        governing_xlayer: ExtendedLayerId,
        ref_tu: u64,
    ) -> impl Iterator<Item = u64> + '_ {
        let history = if governing_xlayer.is_global() {
            Some(&self.rap_history_any)
        } else {
            self.rap_history[usize::from(governing_xlayer.get())].as_ref()
        };
        history
            .into_iter()
            .flat_map(move |history| history.range(..=ref_tu).map(|(&tu, _)| tu))
    }

    pub(super) fn sender_decodable_at(
        &self,
        sending_xlayer: ExtendedLayerId,
        send_tu: u64,
        rap_tu: u64,
    ) -> bool {
        if sending_xlayer.is_global() {
            return true;
        }
        self.rap_history[usize::from(sending_xlayer.get())]
            .as_ref()
            .is_some_and(|history| {
                history
                    .range(rap_tu..=send_tu)
                    .any(|(&rap_t, &rap_t_has_any_leading)| {
                        rap_t == rap_tu || !rap_t_has_any_leading
                    })
            })
    }

    pub(super) fn event_visible_at(&self, event: RapResendEvent, rap_tu: u64) -> bool {
        if event.tu == rap_tu {
            return self.sender_decodable_at(event.sending_xlayer, event.tu, rap_tu);
        }
        event.tu > rap_tu
            && !event.tu_has_any_leading
            && self.sender_decodable_at(event.sending_xlayer, event.tu, rap_tu)
    }

    pub(super) fn anchor_floor(&self) -> Option<u64> {
        self.rap_history_any.keys().next().copied()
    }

    pub(super) fn complete_temporal_unit(&mut self, tu_index: u64) -> Vec<(RapHlsKey, Diagnostic)> {
        let tu_has_any_leading = !self.current_tu_leading_xlayers.is_empty();
        for (key, xlayers) in std::mem::take(&mut self.resent_this_tu) {
            let events = self.resend_events.entry(key).or_default();
            for sending_xlayer in xlayers.iter() {
                events.push(RapResendEvent {
                    tu: tu_index,
                    sending_xlayer,
                    tu_has_any_leading,
                });
            }
        }
        if !self.current_tu_rap_xlayers.is_empty() {
            self.rap_history_any.insert(tu_index, tu_has_any_leading);
            for xlayer in self.current_tu_rap_xlayers.iter() {
                self.rap_history[usize::from(xlayer.get())]
                    .get_or_insert_default()
                    .insert(tu_index, tu_has_any_leading);
            }
        }

        let mut diagnostics = Vec::new();
        let mut pending_list = std::mem::take(&mut self.pending_this_tu);
        for pending in pending_list.drain(..) {
            self.governing_anchors_scratch.clear();
            let mut anchors = std::mem::take(&mut self.governing_anchors_scratch);
            anchors.extend(self.governing_rap_tus(pending.governing_xlayer, tu_index));
            for &rap_tu in &anchors {
                let reference_unit_drops = tu_index > rap_tu && tu_has_any_leading;
                if reference_unit_drops {
                    continue;
                }
                let promoted_satisfied =
                    self.resend_events.get(&pending.key).is_some_and(|events| {
                        events[..pending.promoted_len]
                            .iter()
                            .any(|&event| self.event_visible_at(event, rap_tu))
                    });
                let satisfied = promoted_satisfied
                    || pending.this_tu_resend_xlayers.iter().any(|sending_xlayer| {
                        self.event_visible_at(
                            RapResendEvent {
                                tu: tu_index,
                                sending_xlayer,
                                tu_has_any_leading,
                            },
                            rap_tu,
                        )
                    });
                if satisfied {
                    continue;
                }
                if !self.emitted.insert((pending.key, rap_tu)) {
                    continue;
                }
                diagnostics.push((
                    pending.key,
                    rap_replay_unavailable(pending.key, rap_tu, pending.offset),
                ));
            }
            self.governing_anchors_scratch = anchors;
        }
        self.pending_this_tu = pending_list;
        if let Some(floor) = self.anchor_floor() {
            for events in self.resend_events.values_mut() {
                events.retain(|event| event.tu >= floor);
            }
            self.resend_events.retain(|_, events| !events.is_empty());
        }
        self.current_tu_rap_xlayers.clear();
        self.current_tu_leading_xlayers.clear();
        diagnostics
    }
}

pub(super) fn rap_replay_unavailable(
    key: RapHlsKey,
    rap_tu: u64,
    offset: ByteOffset,
) -> Diagnostic {
    Diagnostic::error(
        "hls/unavailable-at-random-access-point",
        format!(
            "the referenced {} ({}, § {}) was last sent before the random access point at \
             temporal unit {rap_tu} and not resent in or after it; § 7.3.8.1 requires an HLS \
             OBU referenced at a random access point to be resent in the random access point's \
             temporal unit (or provided through external means), since decoding may start there \
             and drop temporal units carrying leading frames",
            key.family(),
            key.describe(),
            key.family_section(),
        ),
    )
    .with_spec_section("7.3.8.1")
    .with_byte_offset(offset)
}

pub(super) fn rap_replay_suppressed_by_external_hls(
    key: RapHlsKey,
    external_hls: &ExternalHlsMode,
) -> bool {
    match external_hls {
        ExternalHlsMode::Disabled => false,
        ExternalHlsMode::Objects(objects) => match key {
            RapHlsKey::SequenceHeader(xlayer, id) => SequenceHeaderId::try_new(id)
                .is_some_and(|id| objects.sequences.contains_key(&(xlayer, id))),
            RapHlsKey::OperatingPointSet { xlayer, ops_id } => objects
                .operating_points
                .contains_key(&(ExtendedLayerId::from_bits(xlayer), ops_id)),
            _ => false,
        },
        ExternalHlsMode::Provided(set) => match key {
            RapHlsKey::SequenceHeader(_, id) => set.has_sequence_header(id),
            RapHlsKey::OperatingPointSet { xlayer, ops_id } => {
                set.has_operating_point_set(xlayer, ops_id)
            }
            RapHlsKey::MultiFrameHeader(..)
            | RapHlsKey::LayerConfigurationRecord { .. }
            | RapHlsKey::Atlas { .. }
            | RapHlsKey::FilmGrain { .. }
            | RapHlsKey::QmLevel { .. } => true,
        },
    }
}

impl ValidatorContext {
    pub(super) fn note_rap_reference(
        &mut self,
        key: RapHlsKey,
        xlayer: ExtendedLayerId,
        offset: ByteOffset,
    ) {
        self.rap_replay.note_reference(key, xlayer, offset);
    }

    pub(super) fn note_frame_rap_references(
        &mut self,
        prefix: &FrameHeaderPrefix,
        resolved: Option<SequenceHeaderId>,
        xlayer: ExtendedLayerId,
        offset: ByteOffset,
    ) {
        if !prefix.cur_mfh_id.is_zero()
            && prefix.cur_mfh_id.in_range()
            && self
                .hls
                .multi_frame_header(xlayer, prefix.cur_mfh_id)
                .is_some()
        {
            self.note_rap_reference(
                RapHlsKey::MultiFrameHeader(xlayer, prefix.cur_mfh_id.get()),
                xlayer,
                offset,
            );
        }
        if let Some(seq_id) = resolved {
            self.note_rap_reference(
                RapHlsKey::SequenceHeader(xlayer, u32::from(seq_id.get())),
                xlayer,
                offset,
            );
        }
    }

    pub(super) fn complete_rap_replay_tu(
        &mut self,
        completed_tu_index: u64,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let diagnostics = self.rap_replay.complete_temporal_unit(completed_tu_index);
        for (key, diagnostic) in diagnostics {
            if rap_replay_suppressed_by_external_hls(key, &options.external_hls) {
                continue;
            }
            report.push(diagnostic);
        }
    }

    pub(super) fn note_seq_lcr_rap_reference(&mut self, obu: &ObuEnvelope<'_>, seq_lcr_id: u8) {
        if seq_lcr_id == 0 {
            return;
        }
        let xlayer = obu.header.extended_layer_id;
        let key = if self.hls.has_local_lcr(xlayer, seq_lcr_id) {
            RapHlsKey::LayerConfigurationRecord {
                xlayer: xlayer.get(),
                id: seq_lcr_id,
            }
        } else if self.hls.global_lcr_xlayer_map(seq_lcr_id).is_some() {
            RapHlsKey::LayerConfigurationRecord {
                xlayer: GLOBAL_XLAYER_ID.get(),
                id: seq_lcr_id,
            }
        } else {
            return;
        };
        self.note_rap_reference(key, xlayer, obu.offset);
    }
}
