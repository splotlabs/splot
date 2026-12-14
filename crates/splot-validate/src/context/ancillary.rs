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
    let decidable = !options.has_external_hls();
    let (fm, ft, off) = (
        obu.header.embedded_layer_id,
        obu.header.temporal_layer_id,
        obu.offset,
    );
    let mask = qm_state.check_frame_qm_refs(setup_qm, active_sequence, fm, ft, decidable, |v| match v {
        FrameQmViolation::LevelUnavailable { level } => {
            emit_err!(report, off, "frame-header/qm-level-unavailable", "7.3.8.9"; "setup_qm_params() has using_qmatrix == 1 and references custom quantizer matrix level {level}, but no quantizer matrix OBU has made that level available (§7.3.8.9: the referenced QM levels must be available, by inclusion of a QM OBU or external means)");
        }
        FrameQmViolation::PlaneCountMismatch { level, recorded, expected } => {
            emit_err!(report, off, "frame-header/qm-plane-count-mismatch", "6.17.6.2"; "setup_qm_params() references custom quantizer matrix level {level}, whose recorded QmNumPlanes {recorded} differs from the active sequence's NumPlanes {expected}");
        }
        FrameQmViolation::MlayerDependencyMissing { level, qm_mlayer } if decidable => {
            emit_err!(report, off, "frame-header/qm-mlayer-dependency-missing", "6.17.6.2"; "setup_qm_params() at obu_mlayer_id {m} references custom quantizer matrix level {level} defined at embedded layer {qm_mlayer}, but the active sequence header's MLayerDependencyMap[{m}][{qm_mlayer}] is 0 (§ 6.17.6.2)", m = fm.get());
        }
        FrameQmViolation::TlayerDependencyMissing { level, qm_tlayer } if decidable => {
            emit_err!(report, off, "frame-header/qm-tlayer-dependency-missing", "6.17.6.2"; "setup_qm_params() at obu_tlayer_id {t} references custom quantizer matrix level {level} defined at temporal layer {qm_tlayer}, but the active sequence header's TLayerDependencyMap[{m}][{t}][{qm_tlayer}] is 0 (§ 6.17.6.2)", t = ft.get(), m = fm.get());
        }
        FrameQmViolation::MlayerDependencyMissing { .. } | FrameQmViolation::TlayerDependencyMissing { .. } => {}
    });
    if decidable { mask } else { 0 }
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
                    .and_then(|id| self.hls.sequence_header(xlayer, id))
                    .map(|h| h.general.mlayer_dependency_map.presence_map());
                let state = self.hls.layer_mut(xlayer);
                match core {
                    Some(c) if c.reached_qm_reset => {
                        state.qm.reset_for_switch_or_ras(
                            obu.header.embedded_layer_id,
                            presence.as_ref(),
                        );
                    }
                    Some(c)
                        if obu.header.obu_type == ObuType::Switch
                            && c.restricted_prediction_switch == Some(false) => {}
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
        let (xlayer, off) = (obu.header.extended_layer_id, obu.offset);
        if let Some(state) = self.hls.layer(xlayer) {
            match state.qm.check_observe(qm) {
                Some(QmObserveViolation::DuplicateResetBetweenFrames) => {
                    emit_err!(report, off, "qm/duplicate-reset-between-frames", "6.12"; "a quantizer matrix OBU with qm_bit_map == 0 is only permitted as the first quantizer matrix OBU between coded frames");
                }
                Some(QmObserveViolation::DuplicateLevelBetweenFrames { overlap_mask }) => {
                    for level in 0..NUM_CUSTOM_QMS {
                        if overlap_mask & (1 << level) != 0 {
                            let prior = state.qm.slots[level].as_ref().map_or_else(String::new, |r| {
                                let m = r.mlayer_id.map_or_else(|| "-1".to_owned(), |v| v.to_string());
                                let t = r.tlayer_id.map_or_else(|| "-1".to_owned(), |v| v.to_string());
                                format!(" (previously specified by a quantizer matrix OBU at embedded layer {m}, temporal layer {t}, data_present={}, num_planes={})", r.data_present, r.num_planes)
                            });
                            emit_err!(report, off, "qm/duplicate-level-between-frames", "6.12"; "quantizer matrix level {level} is specified twice between coded frames{prior}");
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

fn emit_scaling_point_order_diagnostics(
    channel: &str,
    points: &[FilmGrainScalingPoint],
    slot: u8,
    off: ByteOffset,
    report: &mut ValidationReport,
) {
    for i in 1..points.len() {
        let value = points[i].value;
        if value <= points[i - 1].value || value >= 256 {
            emit_err!(report, off, "film-grain/scaling-point-not-increasing", "6.17.10.2"; "film grain slot {slot} {channel} scaling point {i} value {value} must be strictly greater than the previous point and less than 256");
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
    if !film_grain.apply_grain || options.has_external_hls() {
        return None;
    }
    let fgm_id = film_grain.fgm_id?;
    let slot_record = film_grain_state.available.get(usize::from(fgm_id))?;
    let off = obu.offset;
    let Some(rec) = slot_record else {
        emit_err!(report, off, "frame-header/film-grain-model-unavailable", "6.17.10.1"; "film_grain_config() has apply_grain == 1 and references fgm_id {fgm_id}, but no film grain OBU has set FilmGrainPresent[{fgm_id}] == 1 (no received model for that slot)");
        return None;
    };
    let general = &active_sequence.general;
    let (fm, ft) = (obu.header.embedded_layer_id, obu.header.temporal_layer_id);
    if !general.mlayer_dependency_map.depends_on(fm, rec.mlayer_id) {
        emit_err!(report, off, "frame-header/film-grain-mlayer-dependency-missing", "6.17.10.1"; "film_grain_config() at obu_mlayer_id {m} references fgm_id {fgm_id} whose film grain model was defined at embedded layer {rm}, but the active sequence header's MLayerDependencyMap[{m}][{rm}] is 0 (§ 6.17.10.1)", m = fm.get(), rm = rec.mlayer_id.get());
    }
    if !general
        .tlayer_dependency_map
        .depends_on(fm, ft, rec.tlayer_id)
    {
        emit_err!(report, off, "frame-header/film-grain-tlayer-dependency-missing", "6.17.10.1"; "film_grain_config() at obu_tlayer_id {t} references fgm_id {fgm_id} whose film grain model was defined at temporal layer {rt}, but the active sequence header's TLayerDependencyMap[{m}][{t}][{rt}] is 0 (§ 6.17.10.1)", t = ft.get(), rt = rec.tlayer_id.get(), m = fm.get());
    }
    let chroma_idc = u32::from(general.chroma_format_idc.get());
    if rec.chroma_idc <= 3 && rec.chroma_idc != chroma_idc {
        emit_err!(report, off, "frame-header/film-grain-chroma-idc-mismatch", "6.17.10.1"; "film_grain_config() references fgm_id {fgm_id} whose film grain model has FgmChromaIdc {} but the active sequence header's chroma_format_idc is {chroma_idc} (§ 6.17.10.1)", rec.chroma_idc);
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
        let (xlayer, off) = (obu.header.extended_layer_id, obu.offset);
        if fg.update_flags == 0 {
            emit_err!(report, off, "film-grain/update-flags-zero", "6.13"; "fgm_update_flags must not be 0");
        }
        if fg.chroma_idc > 3 {
            emit_err!(report, off, "film-grain/chroma-idc-out-of-range", "6.13"; "fgm_chroma_idc {} must be <= 3", fg.chroma_idc);
        }
        if let Some(state) = self.hls.layer(xlayer) {
            let overlap = state.film_grain.updated_slots_since_coded_frame & fg.update_flags;
            for slot in 0..MAX_FILM_GRAIN {
                if overlap & (1 << slot) != 0 {
                    let prior = state.film_grain.available[slot].map_or_else(String::new, |r| {
                        format!(" (previously updated by a film grain OBU at embedded layer {}, temporal layer {}, fgm_chroma_idc {})", r.mlayer_id.get(), r.tlayer_id.get(), r.chroma_idc)
                    });
                    emit_err!(report, off, "film-grain/duplicate-slot-in-coded-frame-unit", "6.13"; "film grain slot {slot} is updated more than once in the same coded frame unit{prior}");
                }
            }
        }
        for update in &fg.models {
            let (model, slot) = (&update.model, update.slot);
            let channels = [
                ("y", model.num_y_points, &model.point_y),
                ("cb", model.num_cb_points, &model.point_cb),
                ("cr", model.num_cr_points, &model.point_cr),
            ];
            for (ch, count, _) in channels {
                if count > MAX_FILM_GRAIN_SCALING_POINTS {
                    emit_err!(report, off, "film-grain/scaling-points-out-of-range", "6.17.10.2"; "film grain slot {slot} num_{ch}_points {count} > {MAX_FILM_GRAIN_SCALING_POINTS}");
                }
            }
            for (ch, _, points) in channels {
                emit_scaling_point_order_diagnostics(ch, points, slot, off, report);
            }
            if fg.sub_x && fg.sub_y && (model.num_cb_points == 0) != (model.num_cr_points == 0) {
                emit_err!(report, off, "film-grain/chroma-points-not-paired", "6.17.10.2"; "film grain slot {slot}: in 4:2:0, num_cb_points ({}) and num_cr_points ({}) must both be zero or both non-zero", model.num_cb_points, model.num_cr_points);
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

fn compare_timing_across_embedded_layers(
    existing_mlayer: EmbeddedLayerId,
    existing: &TimingInfo,
    new: &TimingInfo,
    obu: &ObuEnvelope<'_>,
) -> Vec<Diagnostic> {
    let (new_m, old_m, off) = (
        obu.header.embedded_layer_id.get(),
        existing_mlayer.get(),
        obu.offset,
    );
    let mut diags = Vec::new();
    let mut check = |rule: &'static str,
                     name: &str,
                     nv: &dyn std::fmt::Display,
                     ov: &dyn std::fmt::Display| {
        diags.push(diag_err!(off, rule, "6.4.12"; "{name} {nv} (obu_mlayer_id {new_m}) differs from {ov} (obu_mlayer_id {old_m}) in the same coded video sequence"));
    };
    if new.num_units_in_display_tick != existing.num_units_in_display_tick {
        check(
            "sequence-header/timing-display-tick-mismatch",
            "num_units_in_display_tick",
            &new.num_units_in_display_tick,
            &existing.num_units_in_display_tick,
        );
    }
    if new.time_scale != existing.time_scale {
        check(
            "sequence-header/timing-time-scale-mismatch",
            "time_scale",
            &new.time_scale,
            &existing.time_scale,
        );
    }
    if new.equal_picture_interval != existing.equal_picture_interval {
        check(
            "sequence-header/timing-equal-picture-interval-mismatch",
            "equal_picture_interval",
            &new.equal_picture_interval,
            &existing.equal_picture_interval,
        );
    }
    if let (Some(old_t), Some(new_t)) = (
        existing.num_ticks_per_picture_minus_1,
        new.num_ticks_per_picture_minus_1,
    ) && new_t != old_t
    {
        check(
            "sequence-header/timing-num-ticks-mismatch",
            "num_ticks_per_picture_minus_1",
            &new_t,
            &old_t,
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
    fn ci_rap_epoch(&self, xlayer: ExtendedLayerId) -> u64 {
        self.ci_rap_started_in_tu[usize::from(xlayer.get())].unwrap_or(0)
    }
    pub(super) fn repair_post_rap_ci_pairings(
        &mut self,
        clk_xlayer: ExtendedLayerId,
        report: &mut ValidationReport,
    ) {
        let (epoch, tu, idx) = (
            self.ci_rap_epoch(clk_xlayer),
            self.cvs.tu_index,
            usize::from(clk_xlayer.get()),
        );
        if self.repaired_post_rap_in_tu[idx] == Some(tu) {
            return;
        }
        self.repaired_post_rap_in_tu[idx] = Some(tu);
        let resent: Vec<_> = self
            .content_interpretations
            .iter()
            .filter(|((x, _), r)| (*x == clk_xlayer || x.is_global()) && r.tu_index >= epoch)
            .map(|((x, m), r)| {
                (
                    *x,
                    *m,
                    r.content,
                    r.offset,
                    r.scan_type_recheck_suppressed,
                    r.timecode_recheck_suppressed,
                )
            })
            .collect();
        for (x, m, content, off, scan_sup, tc_sup) in resent {
            if scan_sup {
                self.recheck_scan_type_after_ci(x, m, &content, off, true, report);
            }
            if tc_sup {
                self.recheck_timecode_n_frames_after_ci(x, m, &content, off, true, report);
            }
        }
    }
    pub(super) fn observe_content_interpretation(
        &mut self,
        obu: &ObuEnvelope<'_>,
        ci: ContentInterpretation,
        report: &mut ValidationReport,
    ) {
        let (xlayer, mlayer, tu) = (
            obu.header.extended_layer_id,
            obu.header.embedded_layer_id,
            self.cvs.tu_index,
        );
        if !xlayer.is_global() {
            self.ci_observed_xlayers.insert(xlayer);
            self.ci_observed_in_tu[usize::from(xlayer.get())][usize::from(mlayer.get())]
                .get_or_insert(obu.offset);
        }
        if let Some(new_timing) = ci.timing_info
            && let Some((em, et, etu)) =
                self.content_interpretations.iter().find_map(|((x, m), r)| {
                    if *x == xlayer && *m != mlayer {
                        r.content.timing_info.map(|t| (*m, t, r.tu_index))
                    } else {
                        None
                    }
                })
        {
            for d in compare_timing_across_embedded_layers(em, &et, &new_timing, obu) {
                self.cvs.defer_or_emit(xlayer, etu, d, report);
            }
        }
        let epoch = self.ci_rap_epoch(xlayer);
        let prev_in_epoch = self
            .content_interpretations
            .get(&(xlayer, mlayer))
            .filter(|r| r.tu_index >= epoch);
        let scan_sup = prev_in_epoch.is_some_and(|e| {
            scan_type_decisive_content(&e.content) == scan_type_decisive_content(&ci)
        });
        let tc_sup = prev_in_epoch.is_some_and(|e| e.content.timing_info == ci.timing_info);
        if !scan_sup {
            self.recheck_scan_type_after_ci(xlayer, mlayer, &ci, obu.offset, false, report);
        }
        if !tc_sup {
            self.recheck_timecode_n_frames_after_ci(xlayer, mlayer, &ci, obu.offset, false, report);
        }
        let rec = ContentInterpretationRecord {
            content: ci,
            offset: obu.offset,
            tu_index: tu,
            scan_type_recheck_suppressed: scan_sup,
            timecode_recheck_suppressed: tc_sup,
        };
        if let Some(existing) = self.content_interpretations.insert((xlayer, mlayer), rec)
            && existing.content.information_differs(&ci)
        {
            let diag = diag_err!(obu.offset, "content-interpretation/repeated-ci-not-identical", "6.14"; "content interpretation OBU for obu_xlayer_id {} / obu_mlayer_id {} is repeated within the coded video sequence with different information (previous copy at byte {})", xlayer.get(), mlayer.get(), existing.offset);
            self.cvs
                .defer_or_emit(xlayer, existing.tu_index, diag, report);
        }
    }
    pub(super) fn resolve_ci_first_celu_for_tu(
        &mut self,
        completed_tu: u64,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if self.ci_observed_xlayers.is_empty() {
            return;
        }
        let external = options.has_external_hls();
        for xlayer in core::mem::take(&mut self.ci_observed_xlayers).iter() {
            let x = usize::from(xlayer.get());
            let row = std::mem::take(&mut self.ci_observed_in_tu[x]);
            if external {
                continue;
            }
            for (m, offset) in row.into_iter().enumerate() {
                let (Some(offset), Ok(m_u8)) = (offset, u8::try_from(m)) else {
                    continue;
                };
                let mlayer = EmbeddedLayerId::from_bits(m_u8);
                let state = self.ci_first_celu[x].get_or_insert_default();
                let Some(first_tu) = state.first_celu_tu else {
                    continue;
                };
                if completed_tu == first_tu {
                    state.first_celu_ci_mlayers.insert(mlayer);
                } else if !state.first_celu_ci_mlayers.contains(mlayer)
                    && state.reported.insert(mlayer)
                {
                    emit_err!(report, offset, "celu/content-interpretation-not-in-first-celu", "7.3.6"; "OBU_CONTENT_INTERPRETATION is present for obu_xlayer_id {} / obu_mlayer_id {} in a coded extended layer unit that is not the first coded extended layer unit of the coded video sequence, but the first coded extended layer unit of the sequence carried no content interpretation for that embedded layer; § 7.3.6 requires a CI present in any coded extended layer unit to also be present in the first coded extended layer unit of the sequence", xlayer.get(), mlayer.get());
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

impl HdrAssociation {
    fn intersect(&self, other: &Self) -> Option<Self> {
        match (self, other) {
            (Self::Universal, x) | (x, Self::Universal) => Some(*x),
            (Self::XLayerWide(a), Self::XLayerWide(b)) => (a == b).then_some(Self::XLayerWide(*a)),
            (Self::XLayerWide(x), Self::Masks(m)) | (Self::Masks(m), Self::XLayerWide(x)) => {
                let idx = usize::from(x.get());
                (m[idx] != 0).then(|| {
                    let mut out = [0u8; 32];
                    out[idx] = m[idx];
                    Self::Masks(out)
                })
            }
            (Self::Masks(a), Self::Masks(b)) => {
                let mut out = [0u8; 32];
                let mut any = false;
                for i in 0..32 {
                    out[i] = a[i] & b[i];
                    any |= out[i] != 0;
                }
                any.then_some(Self::Masks(out))
            }
        }
    }
    fn scope(&self) -> ExtendedLayerId {
        match self {
            Self::Universal => GLOBAL_XLAYER_ID,
            Self::XLayerWide(x) => *x,
            Self::Masks(masks) => {
                let mut only = None;
                for (x, &m) in masks.iter().enumerate() {
                    if m != 0 {
                        if only.is_some() {
                            return GLOBAL_XLAYER_ID;
                        }
                        only = u8::try_from(x).ok().map(ExtendedLayerId::from_bits);
                    }
                }
                only.unwrap_or(GLOBAL_XLAYER_ID)
            }
        }
    }
    fn describe(&self) -> String {
        match self {
            Self::Universal => "all layers".to_owned(),
            Self::XLayerWide(x) => format!("every embedded layer of obu_xlayer_id {}", x.get()),
            Self::Masks(masks) => {
                for (x, &mask) in masks.iter().enumerate() {
                    if mask != 0
                        && let Some(m) = MLayerSet::from_mask(mask).iter().next()
                    {
                        return format!(
                            "embedded layer obu_xlayer_id {x} / obu_mlayer_id {}",
                            m.get()
                        );
                    }
                }
                "all layers".to_owned()
            }
        }
    }
    pub(super) fn touches_xlayer(&self, xlayer: ExtendedLayerId) -> bool {
        match self {
            Self::Universal => true,
            Self::XLayerWide(x) => *x == xlayer,
            Self::Masks(masks) => masks[usize::from(xlayer.get())] != 0,
        }
    }
    fn includes_embedded_pair(&self, xlayer: ExtendedLayerId, mlayer: EmbeddedLayerId) -> bool {
        match self {
            Self::Universal => true,
            Self::XLayerWide(x) => *x == xlayer,
            Self::Masks(masks) => (masks[usize::from(xlayer.get())] & (1u8 << mlayer.get())) != 0,
        }
    }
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

fn derive_hdr_association(
    obu: &ObuEnvelope<'_>,
    h: &MetadataUnitHeader<'_>,
) -> Option<HdrAssociation> {
    let xlayer = obu.header.extended_layer_id;
    match h.layer_idc {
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
                let xmap = h.xlayer_map?;
                let mut maps = h.mlayer_maps.iter();
                for x in 0..31u8 {
                    if xmap & (1 << x) != 0 {
                        let &mm = maps.next()?;
                        if mm != 0 {
                            masks[usize::from(x)] |= mm;
                            any = true;
                        }
                    }
                }
            } else if let [single] = h.mlayer_maps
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
        if let Some(unit) = &short.unit {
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
    }
    pub(super) fn observe_metadata_group(
        &mut self,
        obu: &ObuEnvelope<'_>,
        group: &splot_core::headers::metadata::MetadataGroupObu,
        report: &mut ValidationReport,
    ) {
        for gu in &group.units {
            if let (Some(layer_idc), Some(unit)) = (gu.muh_layer_idc, &gu.unit) {
                self.observe_metadata_unit(
                    obu,
                    &MetadataUnitHeader {
                        layer_idc,
                        xlayer_map: gu.muh_xlayer_map,
                        mlayer_maps: &gu.muh_mlayer_maps,
                    },
                    unit,
                    report,
                );
            }
        }
    }
    fn observe_metadata_unit(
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
        if let MetadataPayload::Timecode(tc) = &unit.payload {
            self.check_timecode_consistency(obu, tc, derive_hdr_association(obu, header), report);
        }
    }
    fn check_hdr_repeat_content(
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
        let Some(assoc) = derive_hdr_association(obu, header) else {
            return;
        };
        let tu = self.cvs.tu_index;
        self.check_hdr_first_coded_picture(obu, &assoc, is_mdcv, report);
        let (rule_id, sec, name) = if is_mdcv {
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
        for rec in &self.hdr_baselines {
            if rec.is_mdcv != is_mdcv || rec.payload == unit.payload {
                continue;
            }
            if let Some(inter) = rec.association.intersect(&assoc) {
                let diag = diag_err!(obu.offset, rule_id, sec; "{name} metadata associated with {} is repeated within the coded video sequence with different content (previous copy at byte {})", inter.describe(), rec.offset);
                self.cvs
                    .defer_or_emit(inter.scope(), rec.tu_index, diag, report);
            }
        }
        if let Some(rec) = self
            .hdr_baselines
            .iter_mut()
            .find(|r| r.is_mdcv == is_mdcv && r.association == assoc)
        {
            rec.payload = unit.payload.clone();
            rec.offset = obu.offset;
            rec.tu_index = tu;
        } else {
            self.hdr_baselines.push(HdrBaselineRecord {
                association: assoc,
                is_mdcv,
                payload: unit.payload.clone(),
                offset: obu.offset,
                tu_index: tu,
            });
        }
    }
    fn check_hdr_first_coded_picture(
        &mut self,
        obu: &ObuEnvelope<'_>,
        assoc: &HdrAssociation,
        is_mdcv: bool,
        report: &mut ValidationReport,
    ) {
        let HdrAssociation::Masks(masks) = assoc else {
            return;
        };
        let current_tu = self.cvs.tu_index;
        let is_suffix = metadata_is_suffix(obu) == Some(true);
        let (mut eager, mut deferred) = (Vec::new(), Vec::new());
        for (x, &mask) in masks.iter().enumerate() {
            let Ok(x_u8) = u8::try_from(x) else { continue };
            let xlayer = ExtendedLayerId::from_bits(x_u8);
            for mlayer in MLayerSet::from_mask(mask).iter() {
                if self.hdr_baselines.iter().any(|r| {
                    r.is_mdcv == is_mdcv && r.association.includes_embedded_pair(xlayer, mlayer)
                }) {
                    continue;
                }
                let Some(seen_tu) =
                    self.embedded_layer_first_picture_seen[x][usize::from(mlayer.get())]
                else {
                    continue;
                };
                if seen_tu == current_tu {
                    if !is_suffix
                        || self
                            .frame_unit
                            .completed_units_for_embedded_layer(xlayer, mlayer)
                            > 0
                    {
                        eager.push((xlayer, mlayer));
                    }
                } else {
                    deferred.push(((xlayer, mlayer), seen_tu));
                }
            }
        }
        if eager.is_empty() && deferred.is_empty() {
            return;
        }
        let (rule_id, sec, name) = if is_mdcv {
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
            let list = late
                .iter()
                .map(|(x, m)| format!("obu_xlayer_id {} / obu_mlayer_id {}", x.get(), m.get()))
                .collect::<Vec<_>>()
                .join(", ");
            diag_err!(obu.offset, rule_id, sec; "{name} metadata first establishes content for embedded layer(s) {list} after that embedded layer's first coded picture of the coded video sequence; it shall be indicated at the first coded picture")
        };
        if !eager.is_empty() {
            report.push(build(&eager));
        }
        for (pair, seen_tu) in deferred {
            self.cvs
                .defer_or_emit(pair.0, seen_tu, build(std::slice::from_ref(&pair)), report);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PicStructGroup {
    Frame,
    SingleField,
    FieldPair,
}

impl PicStructGroup {
    fn from_pic_struct(value: u8) -> Option<Self> {
        match value {
            0 | 7 | 8 => Some(Self::Frame),
            1 | 2 | 9..=12 => Some(Self::SingleField),
            3..=6 => Some(Self::FieldPair),
            _ => None,
        }
    }
    fn required_ci_scan_type_idc(self) -> u8 {
        match self {
            Self::Frame => 1,
            Self::SingleField => 2,
            Self::FieldPair => 3,
        }
    }
    fn describe(self) -> &'static str {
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

#[derive(Debug, Default)]
pub(super) struct ScanTypeCvsState {
    pub(super) scopes: [Option<ScanTypeScope>; 32],
}

struct ScanTypeCiPair {
    ci_xlayer: ExtendedLayerId,
    ci_mlayer: EmbeddedLayerId,
    metadata_offset: ByteOffset,
    ci_offset: ByteOffset,
    at: ByteOffset,
}

fn scan_type_decisive_content(content: &ContentInterpretation) -> (u8, bool) {
    (
        content.scan_type_idc.get(),
        content
            .timing_info
            .is_some_and(|t| !t.equal_picture_interval),
    )
}

fn emit_scan_type_ci_checks(
    cvs: &mut CvsTracker,
    (value, required): (u8, u8),
    (established, bad_interval): (u8, bool),
    p: &ScanTypeCiPair,
    (defer_xlayer, defer_tu): (ExtendedLayerId, u64),
    report: &mut ValidationReport,
) -> bool {
    let mut fired = false;
    if established != 0 && established != required {
        let diag = diag_err!(p.at, "metadata/scan-type-ci-scan-type-mismatch", "6.16.10"; "mps_pic_struct_type {value} (scan-type metadata at byte {}) requires ci_scan_type_idc equal to {required} per Table 6.18, but the content interpretation for obu_xlayer_id {} / obu_mlayer_id {} (at byte {}) establishes ci_scan_type_idc {established} within the coded video sequence", p.metadata_offset, p.ci_xlayer.get(), p.ci_mlayer.get(), p.ci_offset);
        cvs.defer_or_emit(defer_xlayer, defer_tu, diag, report);
        fired = true;
    }
    if matches!(value, 7 | 8) && bad_interval {
        let diag = diag_err!(p.at, "metadata/scan-type-equal-picture-interval-required", "6.16.10"; "mps_pic_struct_type {value} (scan-type metadata at byte {}) requires equal_picture_interval equal to 1 per Table 6.18, but the content interpretation timing_info() for obu_xlayer_id {} / obu_mlayer_id {} (at byte {}) signals equal_picture_interval 0", p.metadata_offset, p.ci_xlayer.get(), p.ci_mlayer.get(), p.ci_offset);
        cvs.defer_or_emit(defer_xlayer, defer_tu, diag, report);
        fired = true;
    }
    fired
}

impl ValidatorContext {
    fn check_scan_type_consistency(
        &mut self,
        obu: &ObuEnvelope<'_>,
        scan: MetadataScanType,
        report: &mut ValidationReport,
    ) {
        let value = scan.mps_pic_struct_type;
        let Some(group) = PicStructGroup::from_pic_struct(value) else {
            return;
        };
        let (scope_key, tu) = (obu.header.extended_layer_id, self.cvs.tu_index);
        for (idx, scope) in self.scan_type.scopes.iter().enumerate() {
            let (Some(scope), Ok(x_u8)) = (scope.as_ref(), u8::try_from(idx)) else {
                continue;
            };
            let key = ExtendedLayerId::from_bits(x_u8);
            if !(key == scope_key || key.is_global() || scope_key.is_global()) {
                continue;
            }
            if let Some(base) = scope.observations.first()
                && let Some(bg) = PicStructGroup::from_pic_struct(base.mps_pic_struct_type)
                && bg != group
            {
                let diag = diag_err!(obu.offset, "metadata/scan-type-pic-struct-group-inconsistent", "6.16.10"; "mps_pic_struct_type {value} falls into Table 6.18 group {{{}}} but mps_pic_struct_type {} (at byte {}) established group {{{}}}; only one group is allowed for all pictures in the coded video sequence", group.describe(), base.mps_pic_struct_type, base.offset, bg.describe());
                self.cvs.defer_or_emit(key, base.tu_index, diag, report);
            }
        }
        let mut eagerly_emitted = [0u8; 32];
        for (&(ci_x, ci_m), rec) in &self.content_interpretations {
            let epoch = self.ci_rap_started_in_tu[usize::from(ci_x.get())].unwrap_or(0);
            if !(scope_key.is_global() || ci_x == scope_key) || rec.tu_index < epoch {
                continue;
            }
            let decisive = scan_type_decisive_content(&rec.content);
            let pair = ScanTypeCiPair {
                ci_xlayer: ci_x,
                ci_mlayer: ci_m,
                metadata_offset: obu.offset,
                ci_offset: rec.offset,
                at: obu.offset,
            };
            if emit_scan_type_ci_checks(
                &mut self.cvs,
                (value, group.required_ci_scan_type_idc()),
                decisive,
                &pair,
                (ci_x, rec.tu_index),
                report,
            ) && rec.tu_index == tu
            {
                eagerly_emitted[usize::from(ci_x.get())] |= 1u8 << ci_m.get();
            }
        }
        self.scan_type.scopes[usize::from(scope_key.get())]
            .get_or_insert_default()
            .observations
            .push(ScanTypeObservation {
                mps_pic_struct_type: value,
                offset: obu.offset,
                tu_index: tu,
                eagerly_emitted,
            });
    }

    fn recheck_scan_type_after_ci(
        &mut self,
        ci_x: ExtendedLayerId,
        ci_m: EmbeddedLayerId,
        content: &ContentInterpretation,
        ci_offset: ByteOffset,
        repair: bool,
        report: &mut ValidationReport,
    ) {
        let decisive = scan_type_decisive_content(content);
        if decisive.0 == 0 && !decisive.1 {
            return;
        }
        let epoch = self.ci_rap_epoch(ci_x);
        let keys: &[ExtendedLayerId] = if ci_x.is_global() {
            &[GLOBAL_XLAYER_ID]
        } else {
            &[ci_x, GLOBAL_XLAYER_ID]
        };
        for &scope_key in keys {
            let Some(scope) = self.scan_type.scopes[usize::from(scope_key.get())].as_ref() else {
                continue;
            };
            for obs in &scope.observations {
                if obs.tu_index < epoch
                    || (repair
                        && (obs.eagerly_emitted[usize::from(ci_x.get())] & (1u8 << ci_m.get()))
                            != 0)
                {
                    continue;
                }
                let Some(group) = PicStructGroup::from_pic_struct(obs.mps_pic_struct_type) else {
                    continue;
                };
                let pair = ScanTypeCiPair {
                    ci_xlayer: ci_x,
                    ci_mlayer: ci_m,
                    metadata_offset: obs.offset,
                    ci_offset,
                    at: ci_offset,
                };
                emit_scan_type_ci_checks(
                    &mut self.cvs,
                    (obs.mps_pic_struct_type, group.required_ci_scan_type_idc()),
                    decisive,
                    &pair,
                    (scope_key, obs.tu_index),
                    report,
                );
            }
        }
    }

    pub(super) fn flush_scan_type_scope(
        &mut self,
        scope_key: ExtendedLayerId,
        keep_from_tu: u64,
        report: &mut ValidationReport,
    ) {
        let established = self.content_interpretations.iter().any(|((x, _), r)| {
            (scope_key.is_global() || *x == scope_key) && r.content.scan_type_idc.get() != 0
        });
        let idx = usize::from(scope_key.get());
        let Some(scope) = self.scan_type.scopes[idx].as_mut() else {
            return;
        };
        if !established
            && let Some(first) = scope
                .observations
                .iter()
                .find(|o| o.tu_index < keep_from_tu)
        {
            emit_warn!(report, first.offset, "metadata/scan-type-ci-scan-type-unestablished", "6.16.10"; "scan-type metadata with mps_pic_struct_type {} (first at byte {}) was signaled, but no content interpretation in scope established a non-zero ci_scan_type_idc within the coded video sequence; the default is ci_scan_type_idc = 0 (unspecified) per AV2 § 7.3.8.11, which satisfies no Table 6.18 restriction — a diagnostic derived from a literal reading of Table 6.18", first.mps_pic_struct_type, first.offset);
        }
        scope.observations.retain(|o| o.tu_index >= keep_from_tu);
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
        Some(assoc) => assoc.touches_xlayer(xlayer),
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

fn max_pic_per_second(timing: &TimingInfo) -> u64 {
    let ticks = if timing.equal_picture_interval {
        (u64::from(timing.num_ticks_per_picture_minus_1.unwrap_or(0)) + 1)
            * u64::from(timing.num_units_in_display_tick)
    } else {
        u64::from(timing.num_units_in_display_tick)
    };
    u64::from(timing.time_scale).div_ceil(ticks)
}

fn timecode_n_frames_error(
    n_frames: u16,
    max_pic: u64,
    ci_x: ExtendedLayerId,
    ci_m: EmbeddedLayerId,
    ci_off: ByteOffset,
    meta_off: ByteOffset,
) -> Diagnostic {
    diag_err!(meta_off, "metadata/timecode-n-frames-exceeds-rate", "6.16.7"; "n_frames {n_frames} (timecode metadata at byte {meta_off}) must be less than maxPicPerSecond {max_pic} = ceil(time_scale / TicksPerPicture), which the content interpretation timing_info() for obu_xlayer_id {} / obu_mlayer_id {} (at byte {ci_off}) establishes with ci_timing_info_present_flag 1", ci_x.get(), ci_m.get())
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
    fn check_timecode_consistency(
        &mut self,
        obu: &ObuEnvelope<'_>,
        timecode: &MetadataTimecode,
        targeting: Option<HdrAssociation>,
        report: &mut ValidationReport,
    ) {
        let (scope_xlayer, tu) = (obu.header.extended_layer_id, self.cvs.tu_index);
        // TODO(spec: AV2-5.17.7-METADATA-TIMECODE): key inference per target set, not per carrier.
        let this = [
            timecode.seconds_value.is_some(),
            timecode.minutes_value.is_some(),
            timecode.hours_value.is_some(),
        ];
        let prev = self.timecode.inference.insert(
            (scope_xlayer, obu.header.embedded_layer_id),
            TimecodeInferenceEntry {
                presence: this,
                prev_tu: tu,
                scope_xlayer,
                targeting,
            },
        );
        for (i, field) in TIMECODE_FIELDS.into_iter().enumerate() {
            if this[i] {
                continue;
            }
            let diagnostic = diag_err!(obu.offset, "metadata/timecode-inferred-without-previous", "6.16.7"; "{field} is not present and is inferred from the previous set of clock timestamp syntax elements in decoding order, but no previous timecode in the coded video sequence carried a present {field}");
            match &prev {
                None => report.push(diagnostic),
                Some(e) if !e.presence[i] => report.push(diagnostic),
                Some(e) if e.prev_tu == tu => {}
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
        for (&(ci_x, ci_m), rec) in &self.content_interpretations {
            let epoch = self.ci_rap_started_in_tu[usize::from(ci_x.get())].unwrap_or(0);
            if !targeting
                .as_ref()
                .is_some_and(|a| a.includes_embedded_pair(ci_x, ci_m))
                || rec.tu_index < epoch
            {
                continue;
            }
            let Some(timing) = rec.content.timing_info else {
                continue;
            };
            let max_pic = max_pic_per_second(&timing);
            if u64::from(timecode.n_frames) >= max_pic {
                if rec.tu_index == tu {
                    eagerly_emitted[usize::from(ci_x.get())] |= 1u8 << ci_m.get();
                }
                let diag = timecode_n_frames_error(
                    timecode.n_frames,
                    max_pic,
                    ci_x,
                    ci_m,
                    rec.offset,
                    obu.offset,
                );
                self.cvs.defer_or_emit(ci_x, rec.tu_index, diag, report);
            }
        }
        self.timecode.observations.push(TimecodeObservation {
            n_frames: timecode.n_frames,
            offset: obu.offset,
            tu_index: tu,
            scope_xlayer,
            targeting,
            eagerly_emitted,
        });
    }
    fn recheck_timecode_n_frames_after_ci(
        &mut self,
        ci_x: ExtendedLayerId,
        ci_m: EmbeddedLayerId,
        content: &ContentInterpretation,
        ci_off: ByteOffset,
        repair: bool,
        report: &mut ValidationReport,
    ) {
        let Some(timing) = content.timing_info else {
            return;
        };
        let (max_pic, epoch) = (max_pic_per_second(&timing), self.ci_rap_epoch(ci_x));
        for obs in &self.timecode.observations {
            if obs.tu_index >= epoch
                && !(repair
                    && (obs.eagerly_emitted[usize::from(ci_x.get())] & (1u8 << ci_m.get())) != 0)
                && u64::from(obs.n_frames) >= max_pic
                && obs
                    .targeting
                    .as_ref()
                    .is_some_and(|a| a.includes_embedded_pair(ci_x, ci_m))
            {
                let diag =
                    timecode_n_frames_error(obs.n_frames, max_pic, ci_x, ci_m, ci_off, obs.offset);
                self.cvs.defer_or_emit(ci_x, obs.tu_index, diag, report);
            }
        }
    }
}
