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
        let ty = obu.header.obu_type;
        if ty.is_reserved() {
            return;
        }
        let xlayer = obu.header.extended_layer_id;
        if ty == ObuType::TemporalDelimiter {
            if xlayer.is_global() {
                if !matches!(self.phase, TemporalUnitPhase::AwaitingDelimiter)
                    && !self.saw_obu_since_delimiter
                {
                    emit_err!(report, obu.offset, "obu-order/duplicate-temporal-delimiter", "7.3.7"; "a temporal unit must start with exactly one global OBU_TEMPORAL_DELIMITER; found a second delimiter with no intervening OBU");
                } else {
                    self.finish(report);
                }
                self.phase = TemporalUnitPhase::GlobalPrefix;
                self.current_coded_xlayer = None;
                self.reported_missing_delimiter = false;
                self.saw_obu_since_delimiter = false;
                self.saw_global_suffix_metadata = false;
                self.coded_frame_started_xlayer.clear();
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
        if ty == ObuType::Padding {
            let inside = matches!(self.phase, TemporalUnitPhase::CodedLayers)
                && self.current_coded_xlayer == Some(xlayer);
            if !xlayer.is_global() && !inside {
                emit_err!(report, obu.offset, "obu-order/padding-non-global-outside-coded-layer", "7.3.7"; "OBU_PADDING outside a coded extended layer unit must use obu_xlayer_id == GLOBAL_XLAYER_ID, found {}", xlayer.get());
            }
        } else if matches!(ty, ObuType::MetadataShort | ObuType::MetadataGroup) {
            if xlayer.is_global() {
                match metadata_is_suffix(obu) {
                    Some(false) => self.observe_global_hls_prefix(obu, report),
                    Some(true) => self.saw_global_suffix_metadata = true,
                    None => {}
                }
            } else {
                self.observe_coded_extended_layer_obu(obu, report);
            }
        } else if is_global_hls_prefix_obu(obu) {
            self.observe_global_hls_prefix(obu, report);
        } else if !xlayer.is_global() {
            self.observe_coded_extended_layer_obu(obu, report);
        }
    }

    pub(super) fn finish(&self, report: &mut ValidationReport) {
        if let (TemporalUnitPhase::GlobalPrefix, Some(off)) = (self.phase, self.delimiter_offset) {
            emit_err!(report, off, "obu-order/temporal-unit-without-coded-layer", "7.3.1"; "a temporal unit must contain at least one coded output frame unit; this one ends without a coded extended layer unit (the stream may be truncated)");
        }
    }

    fn report_missing_delimiter_once(
        &mut self,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        if !self.reported_missing_delimiter {
            self.reported_missing_delimiter = true;
            emit_err!(report, obu.offset, "obu-order/temporal-unit-missing-delimiter", "7.3.7"; "{} appears before a global OBU_TEMPORAL_DELIMITER starts the temporal unit", obu.header.obu_type.spec_name());
        }
    }

    fn observe_global_hls_prefix(&self, obu: &ObuEnvelope<'_>, report: &mut ValidationReport) {
        let name = obu.header.obu_type.spec_name();
        if self.saw_global_suffix_metadata {
            emit_err!(report, obu.offset, "obu-order/global-hls-after-metadata-suffix", "7.3.7"; "{name} with GLOBAL_XLAYER_ID appears after a global suffix metadata OBU (metadata_is_suffix == 1); the global HLS prefix region must precede the coded extended layer units and their suffix metadata");
        } else if matches!(self.phase, TemporalUnitPhase::CodedLayers) {
            emit_err!(report, obu.offset, "obu-order/global-hls-after-coded-layer", "7.3.7"; "{name} with GLOBAL_XLAYER_ID appears after a coded extended layer unit");
        }
    }

    fn observe_coded_extended_layer_obu(
        &mut self,
        obu: &ObuEnvelope<'_>,
        report: &mut ValidationReport,
    ) {
        let xlayer = obu.header.extended_layer_id;
        match self.current_coded_xlayer {
            Some(cur) if xlayer < cur => {
                emit_err!(report, obu.offset, "obu-order/xlayer-order-not-ascending", "7.3.7"; "coded extended layer units must appear in ascending obu_xlayer_id order within a temporal unit (found {} after {})", xlayer.get(), cur.get());
            }
            Some(cur) if xlayer == cur => {}
            _ => self.current_coded_xlayer = Some(xlayer),
        }
        self.phase = TemporalUnitPhase::CodedLayers;
        let is_hls = matches!(
            obu.header.obu_type,
            ObuType::LayerConfigurationRecord
                | ObuType::OperatingPointSet
                | ObuType::AtlasSegment
                | ObuType::SequenceHeader
        );
        if is_hls {
            if self.coded_frame_started_xlayer.contains(xlayer) {
                emit_err!(report, obu.offset, "obu-order/non-global-hls-before-coded-layer", "7.3.6"; "{} for obu_xlayer_id {} appears after the coded frame region of its coded extended layer unit has begun; the HLS header OBUs (LCR / OPS / atlas / sequence header) must precede the coded frame units", obu.header.obu_type.spec_name(), xlayer.get());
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

pub(super) fn metadata_is_suffix(obu: &ObuEnvelope<'_>) -> Option<bool> {
    obu.payload.first().map(|&b| (b & 0x80) != 0)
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
        for entry in self.pending_cross_tu.extract_if(.., |e| e.xlayer == xlayer) {
            match entry.polarity {
                PendingPolarity::CvsScoped => {
                    if let Some(rep) = entry.on_drop {
                        report.push(rep);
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
            "PreCvs deferral is for concrete extended layers only"
        );
        if !xlayer.is_global() {
            self.pending_cross_tu.push(PendingCrossTu {
                xlayer,
                polarity: PendingPolarity::PreCvs,
                primary: diagnostic,
                on_drop: None,
            });
        }
    }
    pub(super) fn flush_completed_tu(&mut self, report: &mut ValidationReport) {
        if self.pending_cross_tu.is_empty() {
            return;
        }
        let tu = self.tu_index;
        let any_started = self.cvs_started_in_tu.contains(&Some(tu));
        for entry in std::mem::take(&mut self.pending_cross_tu) {
            if entry.polarity == PendingPolarity::CvsScoped {
                let started = if entry.xlayer.is_global() {
                    any_started
                } else {
                    self.cvs_started_in_tu[usize::from(entry.xlayer.get())] == Some(tu)
                };
                if !started {
                    report.push(entry.primary);
                } else if let Some(rep) = entry.on_drop {
                    report.push(rep);
                }
            }
        }
    }
    pub(super) fn advance_temporal_unit(&mut self, report: &mut ValidationReport) {
        self.flush_completed_tu(report);
        self.tu_index += 1;
    }
    pub(super) fn drop_pending_for_rules(&mut self, xlayer: ExtendedLayerId, rule_ids: &[&str]) {
        self.pending_cross_tu.retain(|e| {
            !((e.xlayer == xlayer || e.xlayer.is_global())
                && rule_ids.contains(&e.primary.rule_id.as_str()))
        });
    }
}

impl ValidatorContext {
    pub(super) fn complete_tu(
        &mut self,
        end_of_stream: bool,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let completed = self.cvs.tu_index;
        if end_of_stream {
            self.temporal_unit.finish(report);
            self.cvs.flush_completed_tu(report);
        } else {
            self.cvs.advance_temporal_unit(report);
            self.drop_pending_timecode_inference();
        }
        let cmvs_window = self.cmvs.current_cmvs_start_tu_index();
        self.cmvs
            .complete_temporal_unit(completed, |d| report.push(d));
        self.resolve_deferred_doh_constraint(options, report);
        self.resolve_deferred_lcr_msdo_agreement(options, report);
        self.resolve_deferred_cmvs_boundary(options, report);
        self.resolve_global_lcr_group_agreement(completed, options, report);
        self.commit_annex_a_iop_pending(completed, options, report);
        if end_of_stream {
            self.flush_annex_a_iop_window(options, report);
        }
        self.complete_msdo_temporal_unit(report);
        self.rap_replay
            .complete_temporal_unit(completed, options, report);
        if end_of_stream {
            for x in 0u8..32 {
                if self.scan_type.scopes[usize::from(x)].is_some() {
                    self.flush_scan_type_scope(ExtendedLayerId::from_bits(x), u64::MAX, report);
                }
            }
            self.drop_pending_timecode_inference();
            self.frame_unit.finish(report);
        } else {
            self.frames_seen_in_tu.clear();
            self.frame_unit.reset_temporal_unit(report);
            self.clear_frame_header_copy_records();
        }
        self.celu
            .set_doh_flag_active(self.doh_constraint_flag_active_for_completed_tu(cmvs_window));
        self.celu.reset_temporal_unit(report);
        self.resolve_ci_first_celu_for_tu(completed, options, report);
        if end_of_stream {
            self.commit_pending_ref_update();
        } else {
            self.distinct_mlayer.advance_temporal_unit();
        }
    }

    pub(super) fn observe_cvs_boundary_events(
        &mut self,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let xlayer = obu.header.extended_layer_id;
        match obu.header.obu_type {
            ObuType::TemporalDelimiter if xlayer.is_global() => {
                self.complete_tu(false, options, report);
            }
            ObuType::ClosedLoopKey | ObuType::OpenLoopKey | ObuType::RasFrame => {
                if obu.header.obu_type == ObuType::ClosedLoopKey {
                    self.start_cvs_for_xlayer(xlayer, report);
                    self.cmvs.note_clk();
                    self.annex_a_iop.note_clk();
                }
                if matches!(
                    obu.header.obu_type,
                    ObuType::ClosedLoopKey | ObuType::OpenLoopKey
                ) {
                    self.observe_ci_rap(xlayer);
                    self.repair_post_rap_ci_pairings(xlayer, report);
                }
                self.msdo_identity.note_random_access_point();
                self.rap_replay.note_random_access_point(xlayer);
            }
            _ => {}
        }
    }

    pub(super) fn start_cvs_for_xlayer(
        &mut self,
        xlayer: ExtendedLayerId,
        report: &mut ValidationReport,
    ) {
        self.cvs.start_cvs(xlayer, report);
        let tu = self.cvs.tu_index;
        let ci_state = self.ci_first_celu[usize::from(xlayer.get())].get_or_insert_default();
        if ci_state.first_celu_tu != Some(tu) {
            *ci_state = CiFirstCeluState {
                first_celu_tu: Some(tu),
                ..CiFirstCeluState::default()
            };
        }
        for (key, baseline) in &mut self.ops_buffer_delay_sums {
            if (key.xlayer == xlayer || key.xlayer.is_global()) && baseline.tu_index == tu {
                baseline.scope.cvs_epoch = self.cvs.cvs_generation_epoch(key.xlayer);
            }
        }
        self.flush_scan_type_scope(xlayer, tu, report);
        if !xlayer.is_global() {
            self.flush_scan_type_scope(GLOBAL_XLAYER_ID, tu, report);
        }
        self.prune_timecode_scope(xlayer, tu);
        self.emit_pending_timecode_inference(xlayer, report);
        self.sequence_fingerprints
            .retain(|(x, _), &mut (_, rtu)| !(*x == xlayer || x.is_global()) || rtu >= tu);
        self.content_interpretations
            .retain(|(x, _), r| !(*x == xlayer || x.is_global()) || r.tu_index >= tu);
        self.hdr_baselines
            .retain(|r| !r.association.touches_xlayer(xlayer) || r.tu_index >= tu);
        self.embedded_layer_first_picture_seen[usize::from(xlayer.get())] = [None; 8];
        self.distinct_mlayer.reset_cvs(xlayer, tu);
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

#[derive(Debug, Clone, Copy)]
pub(super) struct RapResendEvent {
    pub(super) tu: u64,
    pub(super) senders: XLayerSet,
    pub(super) tu_has_any_leading: bool,
}

#[derive(Debug, Clone)]
pub(super) struct RapPendingReference {
    pub(super) key: RapHlsKey,
    pub(super) governing_xlayer: ExtendedLayerId,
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
    pub(super) rap_history: [BTreeMap<u64, bool>; 32],
    pub(super) rap_history_any: BTreeMap<u64, bool>,
    pub(super) emitted: BTreeSet<(RapHlsKey, u64)>,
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
        let this_tu_resend_xlayers = self.resent_this_tu.get(&key).copied().unwrap_or_default();
        self.pending_this_tu.push(RapPendingReference {
            key,
            governing_xlayer,
            this_tu_resend_xlayers,
            offset,
        });
    }
    fn event_visible_at(&self, event: &RapResendEvent, rap_tu: u64) -> bool {
        !(event.tu != rap_tu && event.tu_has_any_leading)
            && event.senders.iter().any(|sender| {
                sender.is_global()
                    || self.rap_history[usize::from(sender.get())]
                        .range(rap_tu..=event.tu)
                        .any(|(&tu, &has_leading)| tu == rap_tu || !has_leading)
            })
    }

    pub(super) fn complete_temporal_unit(
        &mut self,
        tu_index: u64,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let has_leading = !self.current_tu_leading_xlayers.is_empty();
        if !self.current_tu_rap_xlayers.is_empty() {
            self.rap_history_any.insert(tu_index, has_leading);
            for x in self.current_tu_rap_xlayers.iter() {
                self.rap_history[usize::from(x.get())].insert(tu_index, has_leading);
            }
        }
        for pending in &self.pending_this_tu {
            let (layer, senders) = (pending.governing_xlayer, pending.this_tu_resend_xlayers);
            if senders.contains(layer) || senders.contains(GLOBAL_XLAYER_ID) {
                continue;
            }
            let history = if layer.is_global() {
                &self.rap_history_any
            } else {
                &self.rap_history[usize::from(layer.get())]
            };
            let current = RapResendEvent {
                tu: tu_index,
                senders,
                tu_has_any_leading: has_leading,
            };
            let events = self
                .resend_events
                .get(&pending.key)
                .map_or(&[][..], Vec::as_slice);
            for &rap_tu in history.keys() {
                if tu_index > rap_tu && has_leading {
                    continue;
                }
                let first = events.partition_point(|e| e.tu < rap_tu);
                if self.event_visible_at(&current, rap_tu)
                    || events[first..]
                        .iter()
                        .any(|e| self.event_visible_at(e, rap_tu))
                    || !self.emitted.insert((pending.key, rap_tu))
                    || rap_replay_suppressed_by_external_hls(pending.key, &options.external_hls)
                {
                    continue;
                }
                let (family, sec, desc) = match pending.key {
                    RapHlsKey::SequenceHeader(x, id) => (
                        "sequence header",
                        "7.3.8.6",
                        format!("seq_header_id {id} for obu_xlayer_id {}", x.get()),
                    ),
                    RapHlsKey::MultiFrameHeader(x, id) => (
                        "multi-frame header",
                        "7.3.8.7",
                        format!("mfhId {id} for obu_xlayer_id {}", x.get()),
                    ),
                    RapHlsKey::OperatingPointSet { xlayer, ops_id } => (
                        "operating point set",
                        "7.3.8.5",
                        format!("ops_id {ops_id} for obu_xlayer_id {xlayer}"),
                    ),
                    RapHlsKey::LayerConfigurationRecord { xlayer, id }
                        if xlayer == GLOBAL_XLAYER_ID.get() =>
                    {
                        (
                            "global layer configuration record",
                            "7.3.8.3",
                            format!("lcr_global_config_record_id {id}"),
                        )
                    }
                    RapHlsKey::LayerConfigurationRecord { xlayer, id } => (
                        "local layer configuration record",
                        "7.3.8.3",
                        format!("lcr_local_id {id} for obu_xlayer_id {xlayer}"),
                    ),
                    RapHlsKey::Atlas { xlayer, id } => (
                        "local atlas segment",
                        "7.3.8.4",
                        format!("atlas_segment_id {id} for obu_xlayer_id {xlayer}"),
                    ),
                    RapHlsKey::FilmGrain { slot, .. } => {
                        ("film grain model", "7.3.8.8", format!("fgm_id {slot}"))
                    }
                    RapHlsKey::QmLevel { level, .. } => (
                        "quantizer matrix level",
                        "7.3.8.9",
                        format!("custom quantizer matrix level {level}"),
                    ),
                };
                emit_err!(report, pending.offset, "hls/unavailable-at-random-access-point", "7.3.8.1"; "the referenced {family} ({desc}, § {sec}) was last sent before the random access point at temporal unit {rap_tu} and not resent in or after it; § 7.3.8.1 requires an HLS OBU referenced at a random access point to be resent in the random access point's temporal unit (or provided through external means), since decoding may start there and drop temporal units carrying leading frames");
            }
        }
        self.pending_this_tu.clear();
        if !self.rap_history_any.is_empty() {
            for (&key, &senders) in &self.resent_this_tu {
                self.resend_events
                    .entry(key)
                    .or_default()
                    .push(RapResendEvent {
                        tu: tu_index,
                        senders,
                        tu_has_any_leading: has_leading,
                    });
            }
        }
        self.resent_this_tu.clear();
        self.current_tu_rap_xlayers.clear();
        self.current_tu_leading_xlayers.clear();
    }
}

pub(super) fn rap_replay_suppressed_by_external_hls(
    key: RapHlsKey,
    external_hls: &ExternalHlsMode,
) -> bool {
    match external_hls {
        ExternalHlsMode::Disabled => false,
        ExternalHlsMode::Objects(o) => match key {
            RapHlsKey::SequenceHeader(x, id) => {
                SequenceHeaderId::try_new(id).is_some_and(|id| o.sequences.contains_key(&(x, id)))
            }
            RapHlsKey::OperatingPointSet { xlayer, ops_id } => o
                .operating_points
                .contains_key(&(ExtendedLayerId::from_bits(xlayer), ops_id)),
            _ => false,
        },
        ExternalHlsMode::Provided(set) => match key {
            RapHlsKey::SequenceHeader(_, id) => set.has_sequence_header(id),
            RapHlsKey::OperatingPointSet { xlayer, ops_id } => {
                set.has_operating_point_set(xlayer, ops_id)
            }
            _ => true,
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

    pub(super) fn note_seq_lcr_rap_reference(&mut self, obu: &ObuEnvelope<'_>, seq_lcr_id: u8) {
        if seq_lcr_id == 0 {
            return;
        }
        let xlayer = obu.header.extended_layer_id;
        let key_x = if self.hls.has_local_lcr(xlayer, seq_lcr_id) {
            xlayer.get()
        } else if self.hls.global_lcr_xlayer_map(seq_lcr_id).is_some() {
            GLOBAL_XLAYER_ID.get()
        } else {
            return;
        };
        self.note_rap_reference(
            RapHlsKey::LayerConfigurationRecord {
                xlayer: key_x,
                id: seq_lcr_id,
            },
            xlayer,
            obu.offset,
        );
    }
}
