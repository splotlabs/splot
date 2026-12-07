// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Quantizer-matrix, film-grain, content-interpretation, metadata, scan-type, and timecode checks.

use splot_core::hls_state::ancillary::{FrameQmViolation, QmObserveViolation, QmSlotTable};

use super::*;

pub(super) type QuantizerMatrixState = QmSlotTable<()>;

pub(super) fn frame_qm_reference_checks(
    setup_qm: &SetupQmParams,
    active_sequence: &SequenceHeader,
    qm_state: &QuantizerMatrixState,
    options: &ValidationOptions,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) -> u16 {
    let availability_decidable = !matches!(options.external_hls, ExternalHlsMode::Provided(_));
    let frame_mlayer = obu.header.embedded_layer_id;
    let frame_tlayer = obu.header.temporal_layer_id;
    let available_mask = qm_state.check_frame_qm_refs(
        setup_qm,
        active_sequence,
        frame_mlayer,
        frame_tlayer,
        availability_decidable,
        |violation| match violation {
            FrameQmViolation::LevelUnavailable { level } => {
                report.err(
                    "frame-header/qm-level-unavailable",
                    "7.3.8.9",
                    obu.offset,
                    format!(
                        "setup_qm_params() has using_qmatrix == 1 and references custom \
                         quantizer matrix level {level}, but no quantizer matrix OBU has made \
                         that level available (§7.3.8.9: the referenced QM levels must be \
                         available, by inclusion of a QM OBU or external means)"
                    ),
                );
            }
            FrameQmViolation::PlaneCountMismatch {
                level,
                recorded,
                expected,
            } => {
                report.err(
                    "frame-header/qm-plane-count-mismatch",
                    "6.17.6.2",
                    obu.offset,
                    format!(
                        "setup_qm_params() references custom quantizer matrix level {level}, whose \
                         recorded QmNumPlanes {recorded} differs from the active sequence's \
                         NumPlanes {expected}"
                    ),
                );
            }
            FrameQmViolation::MlayerDependencyMissing { level, qm_mlayer }
                if availability_decidable =>
            {
                report.err(
                    "frame-header/qm-mlayer-dependency-missing",
                    "6.17.6.2",
                    obu.offset,
                    format!(
                        "setup_qm_params() at obu_mlayer_id {fm} references custom quantizer \
                         matrix level {level} defined at embedded layer {qm_mlayer}, but the \
                         active sequence header's MLayerDependencyMap[{fm}][{qm_mlayer}] is 0 \
                         (§ 6.17.6.2)",
                        fm = frame_mlayer.get(),
                    ),
                );
            }
            FrameQmViolation::TlayerDependencyMissing { level, qm_tlayer }
                if availability_decidable =>
            {
                report.err(
                    "frame-header/qm-tlayer-dependency-missing",
                    "6.17.6.2",
                    obu.offset,
                    format!(
                        "setup_qm_params() at obu_tlayer_id {ft} references custom quantizer \
                         matrix level {level} defined at temporal layer {qm_tlayer}, but the \
                         active sequence header's \
                         TLayerDependencyMap[{fm}][{ft}][{qm_tlayer}] is 0 (§ 6.17.6.2)",
                        ft = frame_tlayer.get(),
                        fm = frame_mlayer.get(),
                    ),
                );
            }
            FrameQmViolation::MlayerDependencyMissing { .. }
            | FrameQmViolation::TlayerDependencyMissing { .. } => {}
        },
    );
    if availability_decidable {
        available_mask
    } else {
        0
    }
}

impl ValidatorContext {
    pub(super) fn apply_qm_reset_for_frame(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_picture_in_tu: bool,
        resolved: Option<SequenceHeaderId>,
        core: Option<&FrameHeaderCore>,
    ) {
        let xlayer = obu.header.extended_layer_id;
        match obu.header.obu_type {
            ObuType::ClosedLoopKey | ObuType::OpenLoopKey if first_picture_in_tu => {
                if let Some(state) = self.hls.layers[usize::from(xlayer.get())].as_deref_mut() {
                    state.qm.reset_for_key();
                }
            }
            ObuType::RasFrame | ObuType::Switch => {
                let presence = resolved
                    .and_then(|seq_id| {
                        self.hls
                            .sequence_header(obu.header.extended_layer_id, seq_id)
                    })
                    .map(|header| header.general.mlayer_dependency_map.presence_map());
                let obu_mlayer_id = obu.header.embedded_layer_id;
                let state = self.hls.layer_mut(xlayer);
                match core {
                    Some(core) if core.reached_qm_reset => {
                        state
                            .qm
                            .reset_for_switch_or_ras(obu_mlayer_id, presence.as_ref());
                    }
                    Some(core)
                        if obu.header.obu_type == ObuType::Switch
                            && core.restricted_prediction_switch == Some(false) => {}
                    _ => state.qm.poison_unconfirmed_reset(),
                }
            }
            _ => {}
        }
    }

    pub(super) fn observe_quantizer_matrix(
        &mut self,
        obu: &ObuEnvelope<'_>,
        qm: &QuantizerMatrixObu,
        report: &mut ValidationReport,
    ) {
        let xlayer = obu.header.extended_layer_id;
        if let Some(state) = self.hls.layer(xlayer) {
            match state.qm.check_observe(qm) {
                Some(QmObserveViolation::DuplicateResetBetweenFrames) => {
                    report.err(
                        "qm/duplicate-reset-between-frames",
                        "6.12",
                        obu.offset,
                        "a quantizer matrix OBU with qm_bit_map == 0 is only permitted as the \
                         first quantizer matrix OBU between coded frames",
                    );
                }
                Some(QmObserveViolation::DuplicateLevelBetweenFrames { overlap_mask }) => {
                    for level in 0..NUM_CUSTOM_QMS {
                        if overlap_mask & (1 << level) != 0 {
                            report.err(
                                "qm/duplicate-level-between-frames",
                                "6.12",
                                obu.offset,
                                format!("quantizer matrix level {level} is specified twice between coded frames"),
                            );
                        }
                    }
                }
                None => {}
            }
        }
        self.hls.layer_mut(xlayer).qm.apply_qm(
            obu.header.embedded_layer_id,
            obu.header.temporal_layer_id,
            qm,
            || (),
            |_| (),
        );
        if qm.qm_bit_map == 0 {
            for level in 0..NUM_CUSTOM_QMS {
                self.rap_replay.note_resend(
                    RapHlsKey::QmLevel {
                        xlayer,
                        level: level as u8,
                    },
                    xlayer,
                );
            }
        } else {
            for level in &qm.levels {
                if usize::from(level.level) < NUM_CUSTOM_QMS {
                    self.rap_replay.note_resend(
                        RapHlsKey::QmLevel {
                            xlayer,
                            level: level.level,
                        },
                        xlayer,
                    );
                }
            }
        }
    }
}

pub(super) const MAX_FILM_GRAIN_SCALING_POINTS: u8 = 14;

#[derive(Debug, Clone, Copy)]
pub(super) struct FgmSlotRecord {
    pub(super) chroma_idc: u32,
    pub(super) mlayer_id: EmbeddedLayerId,
    pub(super) tlayer_id: TemporalLayerId,
}

#[derive(Debug, Default)]
pub(super) struct FilmGrainState {
    pub(super) updated_slots_since_coded_frame: u8,
    pub(super) available: [Option<FgmSlotRecord>; MAX_FILM_GRAIN],
}

impl FilmGrainState {
    pub(super) fn reset_coded_frame_window(&mut self) {
        self.updated_slots_since_coded_frame = 0;
    }
}

pub(super) fn emit_scaling_point_order_diagnostics(
    channel: &str,
    points: &[FilmGrainScalingPoint],
    slot: u8,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    for i in 1..points.len() {
        let value = points[i].value;
        if value <= points[i - 1].value || value >= 256 {
            report.err(
                "film-grain/scaling-point-not-increasing",
                "6.17.10.2",
                obu.offset,
                format!(
                    "film grain slot {slot} {channel} scaling point {i} value {value} must be \
                         strictly greater than the previous point and less than 256"
                ),
            );
        }
    }
}

pub(super) fn frame_film_grain_reference_checks(
    film_grain: splot_core::headers::frame::FilmGrainConfig,
    film_grain_state: &FilmGrainState,
    active_sequence: &SequenceHeader,
    options: &ValidationOptions,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) -> Option<u8> {
    if !film_grain.apply_grain {
        return None;
    }
    if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
        return None;
    }
    let fgm_id = film_grain.fgm_id?;
    let slot = usize::from(fgm_id);
    let slot_record = film_grain_state.available.get(slot)?;
    let Some(record) = slot_record else {
        report.err(
            "frame-header/film-grain-model-unavailable",
            "6.17.10.1",
            obu.offset,
            format!(
                "film_grain_config() has apply_grain == 1 and references fgm_id {fgm_id}, but no \
                 film grain OBU has set FilmGrainPresent[{fgm_id}] == 1 (no received model for \
                 that slot)"
            ),
        );
        return None;
    };

    let general = &active_sequence.general;
    let frame_mlayer = obu.header.embedded_layer_id;
    let frame_tlayer = obu.header.temporal_layer_id;

    if !general
        .mlayer_dependency_map
        .depends_on(frame_mlayer, record.mlayer_id)
    {
        report.err(
            "frame-header/film-grain-mlayer-dependency-missing",
            "6.17.10.1",
            obu.offset,
            format!(
                "film_grain_config() at obu_mlayer_id {} references fgm_id {fgm_id} whose film \
                 grain model was defined at embedded layer {}, but the active sequence header's \
                 MLayerDependencyMap[{}][{}] is 0 (§ 6.17.10.1)",
                frame_mlayer.get(),
                record.mlayer_id.get(),
                frame_mlayer.get(),
                record.mlayer_id.get(),
            ),
        );
    }

    if !general
        .tlayer_dependency_map
        .depends_on(frame_mlayer, frame_tlayer, record.tlayer_id)
    {
        report.err(
            "frame-header/film-grain-tlayer-dependency-missing",
            "6.17.10.1",
            obu.offset,
            format!(
                "film_grain_config() at obu_tlayer_id {} references fgm_id {fgm_id} whose film \
                 grain model was defined at temporal layer {}, but the active sequence header's \
                 TLayerDependencyMap[{}][{}][{}] is 0 (§ 6.17.10.1)",
                frame_tlayer.get(),
                record.tlayer_id.get(),
                frame_mlayer.get(),
                frame_tlayer.get(),
                record.tlayer_id.get(),
            ),
        );
    }

    let chroma_format_idc = u32::from(general.chroma_format_idc.get());
    if record.chroma_idc <= 3 && record.chroma_idc != chroma_format_idc {
        report.err(
            "frame-header/film-grain-chroma-idc-mismatch",
            "6.17.10.1",
            obu.offset,
            format!(
                "film_grain_config() references fgm_id {fgm_id} whose film grain model has \
                 FgmChromaIdc {} but the active sequence header's chroma_format_idc is {} \
                 (§ 6.17.10.1)",
                record.chroma_idc, chroma_format_idc,
            ),
        );
    }

    Some(fgm_id)
}

impl ValidatorContext {
    pub(super) fn observe_film_grain(
        &mut self,
        obu: &ObuEnvelope<'_>,
        fg: &FilmGrainObu,
        report: &mut ValidationReport,
    ) {
        let xlayer = obu.header.extended_layer_id;
        if fg.update_flags == 0 {
            report.err(
                "film-grain/update-flags-zero",
                "6.13",
                obu.offset,
                "fgm_update_flags must not be 0",
            );
        }
        if fg.chroma_idc > 3 {
            report.err(
                "film-grain/chroma-idc-out-of-range",
                "6.13",
                obu.offset,
                format!("fgm_chroma_idc {} must be <= 3", fg.chroma_idc),
            );
        }
        if let Some(state) = self.hls.layer(xlayer) {
            let overlap = state.film_grain.updated_slots_since_coded_frame & fg.update_flags;
            for slot in 0..MAX_FILM_GRAIN {
                if overlap & (1 << slot) != 0 {
                    report.err(
                        "film-grain/duplicate-slot-in-coded-frame-unit",
                        "6.13",
                        obu.offset,
                        format!("film grain slot {slot} is updated more than once in the same coded frame unit"),
                    );
                }
            }
        }
        for update in &fg.models {
            let (model, slot) = (&update.model, update.slot);
            for (ch, count, points) in [
                ("y", model.num_y_points, &model.point_y),
                ("cb", model.num_cb_points, &model.point_cb),
                ("cr", model.num_cr_points, &model.point_cr),
            ] {
                if count > MAX_FILM_GRAIN_SCALING_POINTS {
                    report.err(
                        "film-grain/scaling-points-out-of-range",
                        "6.17.10.2",
                        obu.offset,
                        format!("film grain slot {slot} num_{ch}_points {count} > {MAX_FILM_GRAIN_SCALING_POINTS}"),
                    );
                }
                emit_scaling_point_order_diagnostics(ch, points, slot, obu, report);
            }
            if fg.sub_x && fg.sub_y && (model.num_cb_points == 0) != (model.num_cr_points == 0) {
                report.err(
                    "film-grain/chroma-points-not-paired",
                    "6.17.10.2",
                    obu.offset,
                    format!(
                        "film grain slot {slot}: in 4:2:0, num_cb_points ({}) and num_cr_points ({}) must both be zero or both non-zero",
                        model.num_cb_points, model.num_cr_points
                    ),
                );
            }
        }
        let state = self.hls.layer_mut(xlayer);
        state.film_grain.updated_slots_since_coded_frame |= fg.update_flags;
        for update in &fg.models {
            let index = update.slot as usize;
            if index < MAX_FILM_GRAIN {
                state.film_grain.available[index] = Some(FgmSlotRecord {
                    chroma_idc: fg.chroma_idc,
                    mlayer_id: obu.header.embedded_layer_id,
                    tlayer_id: obu.header.temporal_layer_id,
                });
                self.rap_replay.note_resend(
                    RapHlsKey::FilmGrain {
                        xlayer,
                        slot: update.slot,
                    },
                    xlayer,
                );
            }
        }
    }
}

pub(super) type ContentInterpretationKey = (ExtendedLayerId, EmbeddedLayerId);

#[derive(Debug)]
pub(super) struct ContentInterpretationRecord {
    pub(super) content: ContentInterpretation,
    pub(super) offset: ByteOffset,
    pub(super) tu_index: u64,
    pub(super) scan_type_recheck_suppressed: bool,
    pub(super) timecode_recheck_suppressed: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CiFirstCeluState {
    pub(super) first_celu_tu: Option<u64>,
    pub(super) first_celu_ci_mlayers: MLayerSet,
    pub(super) reported: MLayerSet,
}

pub(super) fn compare_timing_across_embedded_layers(
    existing_mlayer: EmbeddedLayerId,
    existing: &TimingInfo,
    new: &TimingInfo,
    obu: &ObuEnvelope<'_>,
) -> Vec<Diagnostic> {
    let (new_m, old_m) = (obu.header.embedded_layer_id.get(), existing_mlayer.get());
    let mut diags = Vec::new();
    let mut check = |rule: &'static str, name: &str, nv: u64, ov: u64| {
        if nv != ov {
            diags.push(
                Diagnostic::error(
                    rule,
                    format!("{name} {nv} (obu_mlayer_id {new_m}) differs from {ov} (obu_mlayer_id {old_m}) in the same coded video sequence"),
                )
                .with_spec_section("6.4.12")
                .with_byte_offset(obu.offset),
            );
        }
    };
    check(
        "sequence-header/timing-display-tick-mismatch",
        "num_units_in_display_tick",
        u64::from(new.num_units_in_display_tick),
        u64::from(existing.num_units_in_display_tick),
    );
    check(
        "sequence-header/timing-time-scale-mismatch",
        "time_scale",
        u64::from(new.time_scale),
        u64::from(existing.time_scale),
    );
    check(
        "sequence-header/timing-equal-picture-interval-mismatch",
        "equal_picture_interval",
        u64::from(new.equal_picture_interval),
        u64::from(existing.equal_picture_interval),
    );
    if let (Some(ot), Some(nt)) = (
        existing.num_ticks_per_picture_minus_1,
        new.num_ticks_per_picture_minus_1,
    ) {
        check(
            "sequence-header/timing-num-ticks-mismatch",
            "num_ticks_per_picture_minus_1",
            u64::from(nt),
            u64::from(ot),
        );
    }
    diags
}

impl ValidatorContext {
    pub(super) fn observe_ci_rap(&mut self, xlayer: ExtendedLayerId) {
        self.ci_rap_started_in_tu[usize::from(xlayer.get())] = Some(self.cvs.tu_index);
        self.cvs.drop_pending_for_rules(
            xlayer,
            &[
                "metadata/scan-type-ci-scan-type-mismatch",
                "metadata/scan-type-equal-picture-interval-required",
                "metadata/timecode-n-frames-exceeds-rate",
            ],
        );
    }

    pub(super) fn ci_rap_epoch(&self, xlayer: ExtendedLayerId) -> u64 {
        self.ci_rap_started_in_tu[usize::from(xlayer.get())].unwrap_or(0)
    }

    pub(super) fn repair_post_rap_ci_pairings(
        &mut self,
        clk_xlayer: ExtendedLayerId,
        report: &mut ValidationReport,
    ) {
        let epoch = self.ci_rap_epoch(clk_xlayer);
        let tu_index = self.cvs.tu_index;
        let clk_idx = usize::from(clk_xlayer.get());
        if self.repaired_post_rap_in_tu[clk_idx] == Some(tu_index) {
            return;
        }
        self.repaired_post_rap_in_tu[clk_idx] = Some(tu_index);
        let resent: Vec<(
            ExtendedLayerId,
            EmbeddedLayerId,
            ContentInterpretation,
            ByteOffset,
            bool,
            bool,
        )> = self
            .content_interpretations
            .iter()
            .filter(|((ci_xlayer, _), record)| {
                (*ci_xlayer == clk_xlayer || ci_xlayer.is_global()) && record.tu_index >= epoch
            })
            .map(|((ci_xlayer, ci_mlayer), record)| {
                (
                    *ci_xlayer,
                    *ci_mlayer,
                    record.content,
                    record.offset,
                    record.scan_type_recheck_suppressed,
                    record.timecode_recheck_suppressed,
                )
            })
            .collect();
        for (ci_xlayer, ci_mlayer, content, ci_offset, scan_suppressed, timecode_suppressed) in
            resent
        {
            if scan_suppressed {
                self.recheck_scan_type_after_ci(
                    ci_xlayer, ci_mlayer, &content, ci_offset, true, report,
                );
            }
            if timecode_suppressed {
                self.recheck_timecode_n_frames_after_ci(
                    ci_xlayer, ci_mlayer, &content, ci_offset, true, report,
                );
            }
        }
    }

    pub(super) fn observe_content_interpretation(
        &mut self,
        obu: &ObuEnvelope<'_>,
        content_interpretation: ContentInterpretation,
        report: &mut ValidationReport,
    ) {
        let xlayer = obu.header.extended_layer_id;
        let mlayer = obu.header.embedded_layer_id;
        let tu_index = self.cvs.tu_index;

        if !xlayer.is_global() {
            self.ci_observed_xlayers.insert(xlayer);
            self.ci_observed_in_tu[usize::from(xlayer.get())][usize::from(mlayer.get())]
                .get_or_insert(obu.offset);
        }

        if let Some(new_timing) = content_interpretation.timing_info
            && let Some((existing_mlayer, existing_timing, existing_tu)) = self
                .content_interpretations
                .iter()
                .find(|((x, m), record)| {
                    *x == xlayer && *m != mlayer && record.content.timing_info.is_some()
                })
                .and_then(|((_, m), record)| {
                    record.content.timing_info.map(|t| (*m, t, record.tu_index))
                })
        {
            for diagnostic in compare_timing_across_embedded_layers(
                existing_mlayer,
                &existing_timing,
                &new_timing,
                obu,
            ) {
                self.cvs
                    .defer_or_emit(xlayer, existing_tu, diagnostic, report);
            }
        }

        let decisive_content_unchanged = self
            .content_interpretations
            .get(&(xlayer, mlayer))
            .is_some_and(|existing| {
                existing.tu_index >= self.ci_rap_epoch(xlayer)
                    && scan_type_decisive_content(&existing.content)
                        == scan_type_decisive_content(&content_interpretation)
            });
        if !decisive_content_unchanged {
            self.recheck_scan_type_after_ci(
                xlayer,
                mlayer,
                &content_interpretation,
                obu.offset,
                false,
                report,
            );
        }
        let scan_type_recheck_suppressed = decisive_content_unchanged;

        let timing_unchanged = self
            .content_interpretations
            .get(&(xlayer, mlayer))
            .is_some_and(|existing| {
                existing.tu_index >= self.ci_rap_epoch(xlayer)
                    && existing.content.timing_info == content_interpretation.timing_info
            });
        if !timing_unchanged {
            self.recheck_timecode_n_frames_after_ci(
                xlayer,
                mlayer,
                &content_interpretation,
                obu.offset,
                false,
                report,
            );
        }
        let timecode_recheck_suppressed = timing_unchanged;

        if let Some(existing) = self.content_interpretations.insert(
            (xlayer, mlayer),
            ContentInterpretationRecord {
                content: content_interpretation,
                offset: obu.offset,
                tu_index,
                scan_type_recheck_suppressed,
                timecode_recheck_suppressed,
            },
        ) && existing
            .content
            .information_differs(&content_interpretation)
        {
            let diagnostic = Diagnostic::error(
                "content-interpretation/repeated-ci-not-identical",
                format!(
                    "content interpretation OBU for obu_xlayer_id {} / obu_mlayer_id {} \
                     is repeated within the coded video sequence with different \
                     information (previous copy at byte {})",
                    xlayer.get(),
                    mlayer.get(),
                    existing.offset
                ),
            )
            .with_spec_section("6.14")
            .with_byte_offset(obu.offset);
            self.cvs
                .defer_or_emit(xlayer, existing.tu_index, diagnostic, report);
        }
    }

    pub(super) fn resolve_ci_first_celu_for_tu(
        &mut self,
        completed_tu_index: u64,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if self.ci_observed_xlayers.is_empty() {
            return;
        }
        let observed_xlayers = self.ci_observed_xlayers;
        self.ci_observed_xlayers.clear();
        let external_provided = matches!(options.external_hls, ExternalHlsMode::Provided(_));
        for xlayer in observed_xlayers.iter() {
            let x = usize::from(xlayer.get());
            let row = std::mem::take(&mut self.ci_observed_in_tu[x]);
            if external_provided {
                continue;
            }
            for (m, offset) in row.into_iter().enumerate() {
                let Some(offset) = offset else {
                    continue;
                };
                let Ok(m_u8) = u8::try_from(m) else {
                    continue;
                };
                let mlayer = EmbeddedLayerId::from_bits(m_u8);
                let state = self.ci_first_celu[x].get_or_insert_default();
                let Some(first_celu_tu) = state.first_celu_tu else {
                    continue;
                };
                if completed_tu_index == first_celu_tu {
                    state.first_celu_ci_mlayers.insert(mlayer);
                } else if !state.first_celu_ci_mlayers.contains(mlayer)
                    && state.reported.insert(mlayer)
                {
                    report.err("celu/content-interpretation-not-in-first-celu", "7.3.6", offset, format!(
                                "OBU_CONTENT_INTERPRETATION is present for obu_xlayer_id {} / \
                                 obu_mlayer_id {} in a coded extended layer unit that is not the \
                                 first coded extended layer unit of the coded video sequence, but \
                                 the first coded extended layer unit of the sequence carried no \
                                 content interpretation for that embedded layer; § 7.3.6 requires a \
                                 CI present in any coded extended layer unit to also be present in \
                                 the first coded extended layer unit of the sequence",
                                xlayer.get(),
                                mlayer.get()
                            ));
                }
            }
        }
    }
}

const LAYER_GLOBAL: u8 = 1;
const LAYER_CURRENT: u8 = 2;
const LAYER_VALUES: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HdrAssociation {
    Universal,
    XLayerWide(ExtendedLayerId),
    Masks([u8; 32]),
}

fn first_pair_in_masks(masks: &[u8; 32]) -> Option<(ExtendedLayerId, EmbeddedLayerId)> {
    for (x, &mask) in masks.iter().enumerate() {
        if mask != 0 {
            let x_u8 = u8::try_from(x).ok()?;
            let m = MLayerSet::from_mask(mask).iter().next()?;
            return Some((ExtendedLayerId::from_bits(x_u8), m));
        }
    }
    None
}

impl HdrAssociation {
    pub(super) fn intersects(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Universal, _) | (_, Self::Universal) => true,
            (Self::XLayerWide(a), Self::XLayerWide(b)) => a == b,
            (Self::XLayerWide(x), Self::Masks(masks))
            | (Self::Masks(masks), Self::XLayerWide(x)) => masks[usize::from(x.get())] != 0,
            (Self::Masks(a), Self::Masks(b)) => a.iter().zip(b).any(|(ma, mb)| (ma & mb) != 0),
        }
    }

    pub(super) fn touches_xlayer(&self, xlayer: ExtendedLayerId) -> bool {
        match self {
            Self::Universal => true,
            Self::XLayerWide(x) => *x == xlayer,
            Self::Masks(masks) => masks[usize::from(xlayer.get())] != 0,
        }
    }

    pub(super) fn concrete_xlayers(&self) -> XLayerSet {
        match self {
            Self::Universal => XLayerSet::default(),
            Self::XLayerWide(x) => {
                let mut set = XLayerSet::default();
                set.insert(*x);
                set
            }
            Self::Masks(masks) => {
                let mut set = XLayerSet::default();
                for (x, &mask) in masks.iter().enumerate() {
                    if mask != 0
                        && let Ok(x_u8) = u8::try_from(x)
                    {
                        set.insert(ExtendedLayerId::from_bits(x_u8));
                    }
                }
                set
            }
        }
    }

    pub(super) fn explicit_masks(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Universal | Self::XLayerWide(_) => None,
            Self::Masks(masks) => Some(masks),
        }
    }

    pub(super) fn includes_embedded_pair(
        &self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
    ) -> bool {
        match self {
            Self::Universal => true,
            Self::XLayerWide(x) => *x == xlayer,
            Self::Masks(masks) => (masks[usize::from(xlayer.get())] & (1u8 << mlayer.get())) != 0,
        }
    }
}

pub(super) fn hdr_intersection_scope(a: &HdrAssociation, b: &HdrAssociation) -> ExtendedLayerId {
    let xlayers = match (a, b) {
        (HdrAssociation::Universal, HdrAssociation::Universal) => XLayerSet::default(),
        (HdrAssociation::Universal, other) | (other, HdrAssociation::Universal) => {
            other.concrete_xlayers()
        }
        (HdrAssociation::XLayerWide(x), _) | (_, HdrAssociation::XLayerWide(x)) => {
            let mut set = XLayerSet::default();
            set.insert(*x);
            set
        }
        (HdrAssociation::Masks(ma), HdrAssociation::Masks(mb)) => {
            let mut set = XLayerSet::default();
            for (x, (&a_mask, &b_mask)) in ma.iter().zip(mb).enumerate() {
                if (a_mask & b_mask) != 0
                    && let Ok(x_u8) = u8::try_from(x)
                {
                    set.insert(ExtendedLayerId::from_bits(x_u8));
                }
            }
            set
        }
    };
    if xlayers.len() == 1
        && let Some(only) = xlayers.iter().next()
    {
        only
    } else {
        GLOBAL_XLAYER_ID
    }
}

pub(super) fn describe_hdr_intersection(a: &HdrAssociation, b: &HdrAssociation) -> String {
    let common_pair = match (a, b) {
        (HdrAssociation::Masks(ma), HdrAssociation::Masks(mb)) => {
            let mut inter = [0u8; 32];
            for ((dst, &am), &bm) in inter.iter_mut().zip(ma).zip(mb) {
                *dst = am & bm;
            }
            first_pair_in_masks(&inter)
        }
        (HdrAssociation::Masks(masks), HdrAssociation::XLayerWide(x))
        | (HdrAssociation::XLayerWide(x), HdrAssociation::Masks(masks)) => {
            MLayerSet::from_mask(masks[usize::from(x.get())])
                .iter()
                .next()
                .map(|m| (*x, m))
        }
        (HdrAssociation::Masks(masks), HdrAssociation::Universal)
        | (HdrAssociation::Universal, HdrAssociation::Masks(masks)) => first_pair_in_masks(masks),
        _ => None,
    };
    if let Some((xlayer, mlayer)) = common_pair {
        return format!(
            "embedded layer obu_xlayer_id {} / obu_mlayer_id {}",
            xlayer.get(),
            mlayer.get()
        );
    }
    match (a, b) {
        (HdrAssociation::XLayerWide(x), _) | (_, HdrAssociation::XLayerWide(x)) => {
            format!("every embedded layer of obu_xlayer_id {}", x.get())
        }
        _ => "all layers".to_owned(),
    }
}

pub(super) fn describe_embedded_pairs(pairs: &[(ExtendedLayerId, EmbeddedLayerId)]) -> String {
    let names: Vec<String> = pairs
        .iter()
        .map(|(xlayer, mlayer)| {
            format!(
                "obu_xlayer_id {} / obu_mlayer_id {}",
                xlayer.get(),
                mlayer.get()
            )
        })
        .collect();
    format!("embedded layer(s) {}", names.join(", "))
}

#[derive(Debug)]
pub(super) struct HdrBaselineRecord {
    pub(super) association: HdrAssociation,
    pub(super) is_mdcv: bool,
    pub(super) payload: MetadataPayload,
    pub(super) offset: ByteOffset,
    pub(super) tu_index: u64,
}

pub(super) struct MetadataUnitHeader<'a> {
    pub(super) layer_idc: u8,
    pub(super) xlayer_map: Option<u32>,
    pub(super) mlayer_maps: &'a [u8],
}

pub(super) fn derive_hdr_association(
    obu: &ObuEnvelope<'_>,
    header: &MetadataUnitHeader<'_>,
) -> Option<HdrAssociation> {
    let xlayer = obu.header.extended_layer_id;
    match header.layer_idc {
        LAYER_GLOBAL if xlayer.is_global() => Some(HdrAssociation::Universal),
        LAYER_GLOBAL => Some(HdrAssociation::XLayerWide(xlayer)),
        LAYER_CURRENT if !xlayer.is_global() => {
            let mut masks = [0u8; 32];
            masks[usize::from(xlayer.get())] = 1u8 << obu.header.embedded_layer_id.get();
            Some(HdrAssociation::Masks(masks))
        }
        LAYER_VALUES => {
            let mut masks = [0u8; 32];
            let mut any = false;
            if xlayer.is_global() {
                let xlayer_map = header.xlayer_map?;
                let mut maps = header.mlayer_maps.iter();
                for x in 0..31u8 {
                    if xlayer_map & (1 << x) == 0 {
                        continue;
                    }
                    let &mlayer_map = maps.next()?;
                    if mlayer_map != 0 {
                        masks[usize::from(x)] |= mlayer_map;
                        any = true;
                    }
                }
            } else if let [single] = header.mlayer_maps
                && *single != 0
            {
                masks[usize::from(xlayer.get())] = *single;
                any = true;
            }
            any.then_some(HdrAssociation::Masks(masks))
        }
        _ => None,
    }
}

impl ValidatorContext {
    pub(super) fn observe_metadata_short(
        &mut self,
        obu: &ObuEnvelope<'_>,
        short: &splot_core::headers::metadata::MetadataShortObu,
        report: &mut ValidationReport,
    ) {
        let Some(unit) = &short.unit else {
            return;
        };
        self.observe_metadata_unit(
            obu,
            &MetadataUnitHeader {
                layer_idc: short.muh_layer_idc,
                xlayer_map: None,
                mlayer_maps: &[],
            },
            unit,
            report,
        );
    }

    pub(super) fn observe_metadata_group(
        &mut self,
        obu: &ObuEnvelope<'_>,
        group: &splot_core::headers::metadata::MetadataGroupObu,
        report: &mut ValidationReport,
    ) {
        for group_unit in &group.units {
            let (Some(layer_idc), Some(unit)) = (group_unit.muh_layer_idc, &group_unit.unit) else {
                continue;
            };
            self.observe_metadata_unit(
                obu,
                &MetadataUnitHeader {
                    layer_idc,
                    xlayer_map: group_unit.muh_xlayer_map,
                    mlayer_maps: &group_unit.muh_mlayer_maps,
                },
                unit,
                report,
            );
        }
    }

    pub(super) fn observe_metadata_unit(
        &mut self,
        obu: &ObuEnvelope<'_>,
        header: &MetadataUnitHeader<'_>,
        unit: &MetadataUnit,
        report: &mut ValidationReport,
    ) {
        self.check_hdr_repeat_content(obu, header, unit, report);
        if let MetadataPayload::ScanType(scan) = &unit.payload {
            self.check_scan_type_consistency(obu, *scan, report);
        }
        if let MetadataPayload::Timecode(timecode) = &unit.payload {
            let targeting = derive_hdr_association(obu, header);
            self.check_timecode_consistency(obu, timecode, targeting, report);
        }
    }

    pub(super) fn check_hdr_repeat_content(
        &mut self,
        obu: &ObuEnvelope<'_>,
        header: &MetadataUnitHeader<'_>,
        unit: &MetadataUnit,
        report: &mut ValidationReport,
    ) {
        let is_mdcv = match unit.payload {
            MetadataPayload::HdrCll(_) => false,
            MetadataPayload::HdrMdcv(_) => true,
            _ => return,
        };
        let Some(association) = derive_hdr_association(obu, header) else {
            return;
        };
        let tu_index = self.cvs.tu_index;
        self.check_hdr_first_coded_picture(obu, &association, is_mdcv, report);
        for record in &self.hdr_baselines {
            if record.is_mdcv != is_mdcv
                || record.payload == unit.payload
                || !record.association.intersects(&association)
            {
                continue;
            }
            let (rule_id, spec_section, unit_name) = if is_mdcv {
                (
                    "metadata/hdr-mdcv-repeat-content-differs",
                    "6.16.6",
                    "metadata_hdr_mdcv",
                )
            } else {
                (
                    "metadata/hdr-cll-repeat-content-differs",
                    "6.16.5",
                    "metadata_hdr_cll",
                )
            };
            let diagnostic = Diagnostic::error(
                rule_id,
                format!(
                    "{unit_name} metadata associated with {} is repeated within the coded \
                     video sequence with different content (previous copy at byte {})",
                    describe_hdr_intersection(&record.association, &association),
                    record.offset
                ),
            )
            .with_spec_section(spec_section)
            .with_byte_offset(obu.offset);
            self.cvs.defer_or_emit(
                hdr_intersection_scope(&record.association, &association),
                record.tu_index,
                diagnostic,
                report,
            );
        }
        if let Some(record) = self
            .hdr_baselines
            .iter_mut()
            .find(|record| record.is_mdcv == is_mdcv && record.association == association)
        {
            record.payload = unit.payload.clone();
            record.offset = obu.offset;
            record.tu_index = tu_index;
        } else {
            self.hdr_baselines.push(HdrBaselineRecord {
                association,
                is_mdcv,
                payload: unit.payload.clone(),
                offset: obu.offset,
                tu_index,
            });
        }
    }

    pub(super) fn check_hdr_first_coded_picture(
        &mut self,
        obu: &ObuEnvelope<'_>,
        association: &HdrAssociation,
        is_mdcv: bool,
        report: &mut ValidationReport,
    ) {
        let Some(masks) = association.explicit_masks() else {
            return;
        };
        let current_tu = self.cvs.tu_index;
        let is_suffix_metadata = metadata_is_suffix(obu) == Some(true);
        let mut eager_late: Vec<(ExtendedLayerId, EmbeddedLayerId)> = Vec::new();
        let mut deferred_late: Vec<((ExtendedLayerId, EmbeddedLayerId), u64)> = Vec::new();
        for (x, &mask) in masks.iter().enumerate() {
            if mask == 0 {
                continue;
            }
            let Ok(x_u8) = u8::try_from(x) else {
                continue;
            };
            let xlayer = ExtendedLayerId::from_bits(x_u8);
            for mlayer in MLayerSet::from_mask(mask).iter() {
                let already_established = self.hdr_baselines.iter().any(|record| {
                    record.is_mdcv == is_mdcv
                        && record.association.includes_embedded_pair(xlayer, mlayer)
                });
                if already_established {
                    continue;
                }
                let Some(seen_tu) =
                    self.embedded_layer_first_picture_seen[x][usize::from(mlayer.get())]
                else {
                    continue;
                };
                let pair = (xlayer, mlayer);
                if seen_tu == current_tu {
                    if is_suffix_metadata
                        && self
                            .frame_unit
                            .completed_units_for_embedded_layer(xlayer, mlayer)
                            == 0
                    {
                        continue;
                    }
                    eager_late.push(pair);
                } else {
                    deferred_late.push((pair, seen_tu));
                }
            }
        }
        if eager_late.is_empty() && deferred_late.is_empty() {
            return;
        }
        let (rule_id, spec_section, unit_name) = if is_mdcv {
            (
                "metadata/hdr-mdcv-first-coded-picture",
                "6.16.6",
                "metadata_hdr_mdcv",
            )
        } else {
            (
                "metadata/hdr-cll-first-coded-picture",
                "6.16.5",
                "metadata_hdr_cll",
            )
        };
        let build = |late: &[(ExtendedLayerId, EmbeddedLayerId)]| {
            Diagnostic::error(
                rule_id,
                format!(
                    "{unit_name} metadata first establishes content for {} after that embedded \
                     layer's first coded picture of the coded video sequence; it shall be \
                     indicated at the first coded picture",
                    describe_embedded_pairs(late)
                ),
            )
            .with_spec_section(spec_section)
            .with_byte_offset(obu.offset)
        };
        if !eager_late.is_empty() {
            report.push(build(&eager_late));
        }
        for (pair, seen_tu) in deferred_late {
            self.cvs
                .defer_or_emit(pair.0, seen_tu, build(std::slice::from_ref(&pair)), report);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PicStructGroup {
    Frame,
    SingleField,
    FieldPair,
}

impl PicStructGroup {
    pub(super) fn from_pic_struct(value: u8) -> Option<Self> {
        match value {
            0 | 7 | 8 => Some(Self::Frame),
            1 | 2 | 9..=12 => Some(Self::SingleField),
            3..=6 => Some(Self::FieldPair),
            _ => None,
        }
    }

    pub(super) fn required_ci_scan_type_idc(self) -> u8 {
        match self {
            Self::Frame => 1,
            Self::SingleField => 2,
            Self::FieldPair => 3,
        }
    }

    pub(super) fn describe(self) -> &'static str {
        match self {
            Self::Frame => "0, 7 or 8",
            Self::SingleField => "1, 2, 9, 10, 11 or 12",
            Self::FieldPair => "3, 4, 5 or 6",
        }
    }
}

#[derive(Debug)]
pub(super) struct ScanTypeObservation {
    pub(super) mps_pic_struct_type: u8,
    pub(super) offset: ByteOffset,
    pub(super) tu_index: u64,
    pub(super) eagerly_emitted: [u8; 32],
}

#[derive(Debug, Default)]
pub(super) struct ScanTypeScope {
    pub(super) observations: Vec<ScanTypeObservation>,
}

impl ScanTypeScope {
    pub(super) fn group_baseline(&self) -> Option<(&ScanTypeObservation, PicStructGroup)> {
        self.observations.first().and_then(|observation| {
            PicStructGroup::from_pic_struct(observation.mps_pic_struct_type)
                .map(|group| (observation, group))
        })
    }
}

#[derive(Debug, Default)]
pub(super) struct ScanTypeCvsState {
    pub(super) scopes: [Option<ScanTypeScope>; 32],
}

pub(super) struct ScanTypeCiPair {
    pub(super) ci_xlayer: ExtendedLayerId,
    pub(super) ci_mlayer: EmbeddedLayerId,
    pub(super) metadata_offset: ByteOffset,
    pub(super) ci_offset: ByteOffset,
    pub(super) at: ByteOffset,
}

pub(super) fn scan_type_decisive_content(content: &ContentInterpretation) -> (u8, bool) {
    (
        content.scan_type_idc.get(),
        content
            .timing_info
            .is_some_and(|timing| !timing.equal_picture_interval),
    )
}

fn scan_type_ci_diagnostic(
    rule_id: &'static str,
    pic_struct: u8,
    requirement: &str,
    subject: &str,
    pair: &ScanTypeCiPair,
    observed: &str,
) -> Diagnostic {
    Diagnostic::error(
        rule_id,
        format!(
            "mps_pic_struct_type {pic_struct} (scan-type metadata at byte {}) requires \
             {requirement} per Table 6.18, but the {subject} for obu_xlayer_id {} / \
             obu_mlayer_id {} (at byte {}) {observed}",
            pair.metadata_offset,
            pair.ci_xlayer.get(),
            pair.ci_mlayer.get(),
            pair.ci_offset,
        ),
    )
    .with_spec_section("6.16.10")
    .with_byte_offset(pair.at)
}

pub(super) fn scan_type_ci_mismatch_error(
    pic_struct: u8,
    required: u8,
    established: u8,
    pair: &ScanTypeCiPair,
) -> Diagnostic {
    scan_type_ci_diagnostic(
        "metadata/scan-type-ci-scan-type-mismatch",
        pic_struct,
        &format!("ci_scan_type_idc equal to {required}"),
        "content interpretation",
        pair,
        &format!("establishes ci_scan_type_idc {established} within the coded video sequence"),
    )
}

pub(super) fn scan_type_equal_picture_interval_error(
    pic_struct: u8,
    pair: &ScanTypeCiPair,
) -> Diagnostic {
    scan_type_ci_diagnostic(
        "metadata/scan-type-equal-picture-interval-required",
        pic_struct,
        "equal_picture_interval equal to 1",
        "content interpretation timing_info()",
        pair,
        "signals equal_picture_interval 0",
    )
}

impl ValidatorContext {
    pub(super) fn check_scan_type_consistency(
        &mut self,
        obu: &ObuEnvelope<'_>,
        scan: MetadataScanType,
        report: &mut ValidationReport,
    ) {
        let value = scan.mps_pic_struct_type;
        let Some(group) = PicStructGroup::from_pic_struct(value) else {
            return;
        };
        let scope_key = obu.header.extended_layer_id;
        let tu_index = self.cvs.tu_index;

        for (idx, scope) in self.scan_type.scopes.iter().enumerate() {
            let Some(scope) = scope.as_ref() else {
                continue;
            };
            let Ok(x_u8) = u8::try_from(idx) else {
                continue;
            };
            let key = ExtendedLayerId::from_bits(x_u8);
            if !(key == scope_key || key.is_global() || scope_key.is_global()) {
                continue;
            }
            let Some((baseline, baseline_group)) = scope.group_baseline() else {
                continue;
            };
            if baseline_group != group {
                let diagnostic = Diagnostic::error(
                    "metadata/scan-type-pic-struct-group-inconsistent",
                    format!(
                        "mps_pic_struct_type {value} falls into Table 6.18 group {{{}}} but \
                         mps_pic_struct_type {} (at byte {}) established group {{{}}}; only one \
                         group is allowed for all pictures in the coded video sequence",
                        group.describe(),
                        baseline.mps_pic_struct_type,
                        baseline.offset,
                        baseline_group.describe(),
                    ),
                )
                .with_spec_section("6.16.10")
                .with_byte_offset(obu.offset);
                self.cvs
                    .defer_or_emit(key, baseline.tu_index, diagnostic, report);
            }
        }

        let required = group.required_ci_scan_type_idc();
        let mut eagerly_emitted = [0u8; 32];
        for ((ci_xlayer, ci_mlayer), record) in &self.content_interpretations {
            if !(scope_key.is_global() || *ci_xlayer == scope_key) {
                continue;
            }
            if record.tu_index < self.ci_rap_epoch(*ci_xlayer) {
                continue;
            }
            let pair = ScanTypeCiPair {
                ci_xlayer: *ci_xlayer,
                ci_mlayer: *ci_mlayer,
                metadata_offset: obu.offset,
                ci_offset: record.offset,
                at: obu.offset,
            };
            let same_tu = record.tu_index == tu_index;
            let established = record.content.scan_type_idc.get();
            if established != 0 && established != required {
                let diagnostic = scan_type_ci_mismatch_error(value, required, established, &pair);
                self.cvs
                    .defer_or_emit(*ci_xlayer, record.tu_index, diagnostic, report);
                if same_tu {
                    eagerly_emitted[usize::from(ci_xlayer.get())] |= 1u8 << ci_mlayer.get();
                }
            }
            if matches!(value, 7 | 8)
                && let Some(timing) = record.content.timing_info
                && !timing.equal_picture_interval
            {
                let diagnostic = scan_type_equal_picture_interval_error(value, &pair);
                self.cvs
                    .defer_or_emit(*ci_xlayer, record.tu_index, diagnostic, report);
                if same_tu {
                    eagerly_emitted[usize::from(ci_xlayer.get())] |= 1u8 << ci_mlayer.get();
                }
            }
        }

        self.scan_type.scopes[usize::from(scope_key.get())]
            .get_or_insert_default()
            .observations
            .push(ScanTypeObservation {
                mps_pic_struct_type: value,
                offset: obu.offset,
                tu_index,
                eagerly_emitted,
            });
    }

    pub(super) fn recheck_scan_type_after_ci(
        &mut self,
        ci_xlayer: ExtendedLayerId,
        ci_mlayer: EmbeddedLayerId,
        content: &ContentInterpretation,
        ci_offset: ByteOffset,
        repair: bool,
        report: &mut ValidationReport,
    ) {
        let (established, bad_interval) = scan_type_decisive_content(content);
        if established == 0 && !bad_interval {
            return;
        }
        let epoch = self.ci_rap_epoch(ci_xlayer);
        let scope_keys: &[ExtendedLayerId] = if ci_xlayer.is_global() {
            &[GLOBAL_XLAYER_ID]
        } else {
            &[ci_xlayer, GLOBAL_XLAYER_ID]
        };
        for &scope_key in scope_keys {
            let Some(scope) = self.scan_type.scopes[usize::from(scope_key.get())].as_ref() else {
                continue;
            };
            for observation in &scope.observations {
                if observation.tu_index < epoch {
                    continue;
                }
                if repair
                    && (observation.eagerly_emitted[usize::from(ci_xlayer.get())]
                        & (1u8 << ci_mlayer.get()))
                        != 0
                {
                    continue;
                }
                let value = observation.mps_pic_struct_type;
                let Some(group) = PicStructGroup::from_pic_struct(value) else {
                    continue;
                };
                let pair = ScanTypeCiPair {
                    ci_xlayer,
                    ci_mlayer,
                    metadata_offset: observation.offset,
                    ci_offset,
                    at: ci_offset,
                };
                if established != 0 {
                    let required = group.required_ci_scan_type_idc();
                    if established != required {
                        let diagnostic =
                            scan_type_ci_mismatch_error(value, required, established, &pair);
                        self.cvs
                            .defer_or_emit(scope_key, observation.tu_index, diagnostic, report);
                    }
                }
                if matches!(value, 7 | 8) && bad_interval {
                    let diagnostic = scan_type_equal_picture_interval_error(value, &pair);
                    self.cvs
                        .defer_or_emit(scope_key, observation.tu_index, diagnostic, report);
                }
            }
        }
    }

    pub(super) fn scan_type_ci_established(&self, scope_key: ExtendedLayerId) -> bool {
        self.content_interpretations
            .iter()
            .any(|((ci_xlayer, _), record)| {
                (scope_key.is_global() || *ci_xlayer == scope_key)
                    && record.content.scan_type_idc.get() != 0
            })
    }

    pub(super) fn flush_scan_type_scope(
        &mut self,
        scope_key: ExtendedLayerId,
        keep_from_tu: u64,
        report: &mut ValidationReport,
    ) {
        let established = self.scan_type_ci_established(scope_key);
        let idx = usize::from(scope_key.get());
        let Some(scope) = self.scan_type.scopes[idx].as_mut() else {
            return;
        };
        if !established
            && let Some(first) = scope
                .observations
                .iter()
                .find(|observation| observation.tu_index < keep_from_tu)
        {
            report.warn(
                "metadata/scan-type-ci-scan-type-unestablished",
                "6.16.10",
                first.offset,
                format!(
                    "scan-type metadata with mps_pic_struct_type {} (first at byte {}) was \
                         signaled, but no content interpretation in scope established a non-zero \
                         ci_scan_type_idc within the coded video sequence; the default is \
                         ci_scan_type_idc = 0 (unspecified) per AV2 § 7.3.8.11, which satisfies \
                         no Table 6.18 restriction — a diagnostic derived from a literal reading \
                         of Table 6.18",
                    first.mps_pic_struct_type, first.offset,
                ),
            );
        }
        scope
            .observations
            .retain(|observation| observation.tu_index >= keep_from_tu);
        if scope.observations.is_empty() {
            self.scan_type.scopes[idx] = None;
        }
    }
}

fn targets_xlayer_cvs(
    targeting: Option<&HdrAssociation>,
    scope: ExtendedLayerId,
    xlayer: ExtendedLayerId,
) -> bool {
    match targeting {
        Some(association) => association.touches_xlayer(xlayer),
        None => scope.is_global() || scope == xlayer,
    }
}

#[derive(Debug)]
pub(super) struct TimecodeObservation {
    pub(super) n_frames: u16,
    pub(super) offset: ByteOffset,
    pub(super) tu_index: u64,
    pub(super) scope_xlayer: ExtendedLayerId,
    pub(super) targeting: Option<HdrAssociation>,
    pub(super) eagerly_emitted: [u8; 32],
}

#[derive(Debug)]
pub(super) struct TimecodeInferenceEntry {
    pub(super) presence: [bool; 3],
    pub(super) prev_tu: u64,
    pub(super) scope_xlayer: ExtendedLayerId,
    pub(super) targeting: Option<HdrAssociation>,
}

#[derive(Debug, Default)]
pub(super) struct TimecodeCvsState {
    pub(super) inference: BTreeMap<(ExtendedLayerId, EmbeddedLayerId), TimecodeInferenceEntry>,
    pub(super) observations: Vec<TimecodeObservation>,
    pub(super) pending_inference: Vec<PendingTimecodeInference>,
}

#[derive(Debug)]
pub(super) struct PendingTimecodeInference {
    pub(super) xlayer: ExtendedLayerId,
    pub(super) targeting: Option<HdrAssociation>,
    pub(super) diagnostic: Diagnostic,
}

const TIMECODE_FIELDS: [&str; 3] = ["seconds_value", "minutes_value", "hours_value"];

pub(super) fn timecode_ci_in_scope(
    targeting: Option<&HdrAssociation>,
    ci_xlayer: ExtendedLayerId,
    ci_mlayer: EmbeddedLayerId,
) -> bool {
    match targeting {
        Some(association) => association.includes_embedded_pair(ci_xlayer, ci_mlayer),
        None => false,
    }
}

pub(super) fn max_pic_per_second(timing: &TimingInfo) -> u64 {
    let ticks_per_picture = if timing.equal_picture_interval {
        let ticks_minus_1 = u64::from(timing.num_ticks_per_picture_minus_1.unwrap_or(0));
        (ticks_minus_1 + 1) * u64::from(timing.num_units_in_display_tick)
    } else {
        u64::from(timing.num_units_in_display_tick)
    };
    let time_scale = u64::from(timing.time_scale);
    time_scale.div_ceil(ticks_per_picture)
}

pub(super) fn timecode_n_frames_error(
    n_frames: u16,
    max_pic_per_second: u64,
    ci_xlayer: ExtendedLayerId,
    ci_mlayer: EmbeddedLayerId,
    ci_offset: ByteOffset,
    metadata_offset: ByteOffset,
) -> Diagnostic {
    Diagnostic::error(
        "metadata/timecode-n-frames-exceeds-rate",
        format!(
            "n_frames {n_frames} (timecode metadata at byte {metadata_offset}) must be less than \
             maxPicPerSecond {max_pic_per_second} = ceil(time_scale / TicksPerPicture), which the \
             content interpretation timing_info() for obu_xlayer_id {} / obu_mlayer_id {} (at byte \
             {ci_offset}) establishes with ci_timing_info_present_flag 1",
            ci_xlayer.get(),
            ci_mlayer.get(),
        ),
    )
    .with_spec_section("6.16.7")
    .with_byte_offset(metadata_offset)
}

impl ValidatorContext {
    pub(super) fn prune_timecode_scope(&mut self, clk_xlayer: ExtendedLayerId, keep_from_tu: u64) {
        self.timecode.observations.retain(|o| {
            o.tu_index >= keep_from_tu
                || !targets_xlayer_cvs(o.targeting.as_ref(), o.scope_xlayer, clk_xlayer)
        });
        self.timecode.inference.retain(|_, e| {
            e.prev_tu >= keep_from_tu
                || !targets_xlayer_cvs(e.targeting.as_ref(), e.scope_xlayer, clk_xlayer)
        });
    }

    pub(super) fn emit_pending_timecode_inference(
        &mut self,
        xlayer: ExtendedLayerId,
        report: &mut ValidationReport,
    ) {
        for entry in self.timecode.pending_inference.extract_if(.., |e| {
            targets_xlayer_cvs(e.targeting.as_ref(), e.xlayer, xlayer)
        }) {
            report.push(entry.diagnostic);
        }
    }

    pub(super) fn drop_pending_timecode_inference(&mut self) {
        self.timecode.pending_inference.clear();
    }

    pub(super) fn check_timecode_consistency(
        &mut self,
        obu: &ObuEnvelope<'_>,
        timecode: &MetadataTimecode,
        targeting: Option<HdrAssociation>,
        report: &mut ValidationReport,
    ) {
        let scope_xlayer = obu.header.extended_layer_id;
        // TODO(spec: AV2-5.17.7-METADATA-TIMECODE): key inference per target set, not per carrier.
        let inference_key = (scope_xlayer, obu.header.embedded_layer_id);
        let tu_index = self.cvs.tu_index;

        let this = [
            timecode.seconds_value.is_some(),
            timecode.minutes_value.is_some(),
            timecode.hours_value.is_some(),
        ];
        let prev = self.timecode.inference.insert(
            inference_key,
            TimecodeInferenceEntry {
                presence: this,
                prev_tu: tu_index,
                scope_xlayer,
                targeting,
            },
        );
        for (index, field) in TIMECODE_FIELDS.into_iter().enumerate() {
            if this[index] {
                continue;
            }
            let diagnostic = Diagnostic::error(
                "metadata/timecode-inferred-without-previous",
                format!(
                    "{field} is not present and is inferred from the previous set of clock \
                     timestamp syntax elements in decoding order, but no previous timecode \
                     in the coded video sequence carried a present {field}"
                ),
            )
            .with_spec_section("6.16.7")
            .with_byte_offset(obu.offset);
            match &prev {
                None => report.push(diagnostic),
                Some(entry) if !entry.presence[index] => report.push(diagnostic),
                Some(entry) if entry.prev_tu == tu_index => {}
                Some(_) => self
                    .timecode
                    .pending_inference
                    .push(PendingTimecodeInference {
                        xlayer: scope_xlayer,
                        targeting,
                        diagnostic,
                    }),
            }
        }

        let mut eagerly_emitted = [0u8; 32];
        for ((ci_xlayer, ci_mlayer), record) in &self.content_interpretations {
            if !timecode_ci_in_scope(targeting.as_ref(), *ci_xlayer, *ci_mlayer) {
                continue;
            }
            if record.tu_index < self.ci_rap_epoch(*ci_xlayer) {
                continue;
            }
            let Some(timing) = record.content.timing_info else {
                continue;
            };
            let max_pic = max_pic_per_second(&timing);
            if u64::from(timecode.n_frames) >= max_pic {
                let diagnostic = timecode_n_frames_error(
                    timecode.n_frames,
                    max_pic,
                    *ci_xlayer,
                    *ci_mlayer,
                    record.offset,
                    obu.offset,
                );
                if record.tu_index == tu_index {
                    eagerly_emitted[usize::from(ci_xlayer.get())] |= 1u8 << ci_mlayer.get();
                }
                self.cvs
                    .defer_or_emit(*ci_xlayer, record.tu_index, diagnostic, report);
            }
        }

        self.timecode.observations.push(TimecodeObservation {
            n_frames: timecode.n_frames,
            offset: obu.offset,
            tu_index,
            scope_xlayer,
            targeting,
            eagerly_emitted,
        });
    }

    pub(super) fn recheck_timecode_n_frames_after_ci(
        &mut self,
        ci_xlayer: ExtendedLayerId,
        ci_mlayer: EmbeddedLayerId,
        content: &ContentInterpretation,
        ci_offset: ByteOffset,
        repair: bool,
        report: &mut ValidationReport,
    ) {
        let Some(timing) = content.timing_info else {
            return;
        };
        let max_pic = max_pic_per_second(&timing);
        let epoch = self.ci_rap_epoch(ci_xlayer);
        for observation in self.timecode.observations.iter().filter(|observation| {
            observation.tu_index >= epoch
                && !(repair
                    && (observation.eagerly_emitted[usize::from(ci_xlayer.get())]
                        & (1u8 << ci_mlayer.get()))
                        != 0)
                && u64::from(observation.n_frames) >= max_pic
                && timecode_ci_in_scope(observation.targeting.as_ref(), ci_xlayer, ci_mlayer)
        }) {
            let diagnostic = timecode_n_frames_error(
                observation.n_frames,
                max_pic,
                ci_xlayer,
                ci_mlayer,
                ci_offset,
                observation.offset,
            );
            self.cvs
                .defer_or_emit(ci_xlayer, observation.tu_index, diagnostic, report);
        }
    }
}
