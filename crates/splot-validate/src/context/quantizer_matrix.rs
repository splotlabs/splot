// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Quantizer-matrix state and frame-reference checks.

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
                report.push(frame_header_error(
                    "frame-header/qm-level-unavailable",
                    "7.3.8.9",
                    obu,
                    format!(
                        "setup_qm_params() has using_qmatrix == 1 and references custom \
                         quantizer matrix level {level}, but no quantizer matrix OBU has made \
                         that level available (§7.3.8.9: the referenced QM levels must be \
                         available, by inclusion of a QM OBU or external means)"
                    ),
                ));
            }
            FrameQmViolation::PlaneCountMismatch {
                level,
                recorded,
                expected,
            } => {
                report.push(frame_header_error(
                    "frame-header/qm-plane-count-mismatch",
                    "6.17.6.2",
                    obu,
                    format!(
                        "setup_qm_params() references custom quantizer matrix level {level}, whose \
                         recorded QmNumPlanes {recorded} differs from the active sequence's \
                         NumPlanes {expected}"
                    ),
                ));
            }
            FrameQmViolation::MlayerDependencyMissing { level, qm_mlayer }
                if availability_decidable =>
            {
                report.push(frame_header_error(
                    "frame-header/qm-mlayer-dependency-missing",
                    "6.17.6.2",
                    obu,
                    format!(
                        "setup_qm_params() at obu_mlayer_id {fm} references custom quantizer \
                         matrix level {level} defined at embedded layer {qm_mlayer}, but the \
                         active sequence header's MLayerDependencyMap[{fm}][{qm_mlayer}] is 0 \
                         (§ 6.17.6.2)",
                        fm = frame_mlayer.get(),
                    ),
                ));
            }
            FrameQmViolation::TlayerDependencyMissing { level, qm_tlayer }
                if availability_decidable =>
            {
                report.push(frame_header_error(
                    "frame-header/qm-tlayer-dependency-missing",
                    "6.17.6.2",
                    obu,
                    format!(
                        "setup_qm_params() at obu_tlayer_id {ft} references custom quantizer \
                         matrix level {level} defined at temporal layer {qm_tlayer}, but the \
                         active sequence header's \
                         TLayerDependencyMap[{fm}][{ft}][{qm_tlayer}] is 0 (§ 6.17.6.2)",
                        ft = frame_tlayer.get(),
                        fm = frame_mlayer.get(),
                    ),
                ));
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
        self.emit_quantizer_matrix_diagnostics(obu, qm, report);
        self.check_quantizer_matrix(obu, qm);
    }

    pub(super) fn emit_quantizer_matrix_diagnostics(
        &self,
        obu: &ObuEnvelope<'_>,
        qm: &QuantizerMatrixObu,
        report: &mut ValidationReport,
    ) {
        let Some(state) = self.hls.layer(obu.header.extended_layer_id) else {
            return;
        };
        match state.qm.check_observe(qm) {
            Some(QmObserveViolation::DuplicateResetBetweenFrames) => {
                report.push(
                    Diagnostic::error(
                        "qm/duplicate-reset-between-frames",
                        "a quantizer matrix OBU with qm_bit_map == 0 is only permitted as the \
                         first quantizer matrix OBU between coded frames",
                    )
                    .with_spec_section("6.12")
                    .with_byte_offset(obu.offset),
                );
            }
            Some(QmObserveViolation::DuplicateLevelBetweenFrames { overlap_mask }) => {
                for level in 0..NUM_CUSTOM_QMS {
                    if overlap_mask & (1 << level) == 0 {
                        continue;
                    }
                    let prior = match &state.qm.slots[level] {
                        Some(record) => format!(
                            " (previously specified by a quantizer matrix OBU at embedded layer {}, \
                             temporal layer {}, data_present={}, num_planes={})",
                            record
                                .mlayer_id
                                .map_or_else(|| "-1".to_owned(), |m| m.to_string()),
                            record
                                .tlayer_id
                                .map_or_else(|| "-1".to_owned(), |t| t.to_string()),
                            record.data_present,
                            record.num_planes,
                        ),
                        None => String::new(),
                    };
                    report.push(
                        Diagnostic::error(
                            "qm/duplicate-level-between-frames",
                            format!(
                                "quantizer matrix level {level} is specified twice between coded \
                                 frames{prior}"
                            ),
                        )
                        .with_spec_section("6.12")
                        .with_byte_offset(obu.offset),
                    );
                }
            }
            None => {}
        }
    }

    pub(super) fn check_quantizer_matrix(
        &mut self,
        obu: &ObuEnvelope<'_>,
        qm: &QuantizerMatrixObu,
    ) {
        let xlayer = obu.header.extended_layer_id;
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
