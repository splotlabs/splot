// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! High-level output state consumed by one selected-layer decode.

use std::sync::Arc;

use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::buffer_removal_timing::parse_buffer_removal_timing;
use splot_core::headers::content_interpretation::{
    ContentInterpretation, parse_content_interpretation,
};
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::layer_config_record::{
    LayerConfigurationRecord, parse_layer_config_record,
};
use splot_core::headers::metadata::{
    MetadataUnit, parse_metadata_group, parse_metadata_short, type_matches_payload,
};
use splot_core::headers::operating_point_set::{OperatingPointSet, parse_operating_point_set};
use splot_core::headers::quantizer_matrix::{
    FundamentalQmTransform, QuantizerMatrixLevel, parse_quantizer_matrix,
};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::hls::{MfhId, MultiFrameHeaderRecord, parse_multi_frame_header};
use splot_core::hls_state::ancillary::{
    ContentInterpretationState, FrameQmViolation, MetadataAction, MetadataScopeStore,
    MfhResolveError, MfhSlotTable, QmObserveViolation, QmSlotTable,
};
use splot_core::hls_state::lcr::{LcrViolation, annex_a_lcr_satisfied, validate_lcr_record};
use splot_core::obu::finish_obu_payload;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType};
use splot_recon::QmUserPlane;

use super::{PipelineFrameRate, unsupported_feature_at, unsupported_with_spec};
use crate::bitstream::stream_plan::DecodeSourceIssue;
use crate::bitstream::tile_payload::{FrameUserQmLevel, FrameUserQmLevels};
use crate::error::{DecodeError, DecodeHeaderStateError, Result};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FrameOutputEffects {
    pub(crate) content_interpretation: Option<ContentInterpretation>,
    pub(crate) metadata: Vec<MetadataUnit>,
    pub(crate) atlas: Vec<crate::AtlasAssociation>,
}

impl FrameOutputEffects {
    #[cfg(test)]
    pub(crate) const fn empty() -> Self {
        Self {
            content_interpretation: None,
            metadata: Vec::new(),
            atlas: Vec::new(),
        }
    }

    pub(crate) fn frame_rate(&self, fallback: PipelineFrameRate) -> PipelineFrameRate {
        let Some(timing) = self
            .content_interpretation
            .and_then(|content| content.timing_info)
        else {
            return fallback;
        };
        let ticks = timing
            .num_ticks_per_picture_minus_1
            .map_or(1, |minus_1| minus_1.saturating_add(1));
        let denominator = timing.num_units_in_display_tick.saturating_mul(ticks);
        if denominator == 0 {
            fallback
        } else {
            PipelineFrameRate {
                numerator: timing.time_scale,
                denominator,
            }
        }
    }

    pub(crate) fn validate_for_output(&self) -> Result<()> {
        if self
            .content_interpretation
            .is_some_and(|content| content.reserved_2bit != 0)
        {
            return Err(unsupported_with_spec(
                "content_interpretation_reserved_bits",
                None,
                "content interpretation reserved bits must be zero",
                "6.14",
            ));
        }
        if self
            .metadata
            .iter()
            .any(|unit| !type_matches_payload(unit.metadata_type, &unit.payload))
        {
            return Err(unsupported_with_spec(
                "metadata_payload_type",
                None,
                "attached metadata payload does not match its metadata_type",
                "6.16.1",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BrtCount {
    None,
    One,
    Multiple,
}

pub(crate) struct OutputEffectState {
    mfh: MfhSlotTable,
    qm: QmSlotTable<Option<FrameUserQmLevel>>,
    ci: ContentInterpretationState,
    active_xlayer: ExtendedLayerId,
    local_lcr_tu: Option<u64>,
    local_lcr_in_cvs: bool,
    global_lcr_xlayers: [Option<u32>; 8],
    brt_count: BrtCount,
    second_brt_offset: Option<ByteOffset>,
    ops_counts: [[u8; 16]; 32],
    metadata: MetadataScopeStore,
    tu_index: u64,
}

impl OutputEffectState {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::new_for_xlayer(ExtendedLayerId::from_bits(0))
    }

    pub(crate) fn new_for_xlayer(active_xlayer: ExtendedLayerId) -> Self {
        Self {
            mfh: MfhSlotTable::default(),
            qm: QmSlotTable::default(),
            ci: ContentInterpretationState::default(),
            active_xlayer,
            local_lcr_tu: None,
            local_lcr_in_cvs: false,
            global_lcr_xlayers: [None; 8],
            brt_count: BrtCount::None,
            second_brt_offset: None,
            ops_counts: [[0; 16]; 32],
            metadata: MetadataScopeStore::default(),
            tu_index: 0,
        }
    }

    pub(crate) fn set_tu_index(&mut self, tu_index: u64) {
        self.tu_index = tu_index;
    }

    pub(super) fn note_local_lcr(&mut self) {
        self.local_lcr_tu = Some(self.tu_index);
        self.local_lcr_in_cvs = true;
    }

    pub(crate) fn apply_global_lcr(&mut self, id: u8, xlayer_map: u32) {
        if let Some(slot) = self.global_lcr_xlayers.get_mut(usize::from(id)) {
            *slot = Some(xlayer_map);
        }
    }

    pub(crate) fn apply_ops_record(&mut self, ops: &OperatingPointSet) {
        if ops.reset_flag
            && let Some(row) = self.ops_counts.get_mut(usize::from(ops.xlayer_id.get()))
        {
            *row = [0; 16];
        }
        self.apply_ops_entry(ops.xlayer_id, ops.ops_id, ops.ops_cnt);
    }

    pub(crate) fn apply_ops_entry(&mut self, xlayer: ExtendedLayerId, ops_id: u8, ops_cnt: u8) {
        if let Some(slot) = self
            .ops_counts
            .get_mut(usize::from(xlayer.get()))
            .and_then(|row| row.get_mut(usize::from(ops_id)))
        {
            *slot = ops_cnt;
        }
    }

    pub(crate) fn begin_temporal_unit(&mut self) {
        self.tu_index = self.tu_index.saturating_add(1);
        self.qm.clear_protected();
        self.ci.begin_temporal_unit();
    }

    pub(crate) fn observe_prefix_obu(
        &mut self,
        envelope: ObuEnvelope<'_>,
        sequence: &SequenceHeader,
    ) -> Result<()> {
        match envelope.header.obu_type {
            ObuType::TemporalDelimiter => self.begin_temporal_unit(),
            ObuType::LayerConfigurationRecord => self.note_local_lcr(),
            ObuType::OperatingPointSet => self.observe_ops(envelope)?,
            ObuType::MultiFrameHeader => self.observe_mfh(envelope, sequence)?,
            ObuType::BufferRemovalTiming => self.observe_brt(envelope)?,
            ObuType::QuantizationMatrix => self.observe_qm(envelope, sequence)?,
            ObuType::ContentInterpretation => self.observe_ci(envelope, sequence)?,
            ObuType::MetadataShort | ObuType::MetadataGroup => {
                self.observe_metadata(envelope, false)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn observe_suffix_obu(&mut self, envelope: ObuEnvelope<'_>) -> Result<()> {
        match envelope.header.obu_type {
            ObuType::Padding => Ok(()),
            ObuType::MetadataShort | ObuType::MetadataGroup => {
                self.observe_metadata(envelope, true)
            }
            _ => Err(unsupported_feature_at(
                "output_effect_suffix_order",
                envelope.offset,
                "coded-frame suffixes may contain only suffix metadata and padding",
                "7.3.3",
            )),
        }
    }

    pub(crate) fn mfh_record(&self, id: MfhId) -> Option<&MultiFrameHeaderRecord> {
        self.mfh.get(id)
    }

    pub(crate) fn resolve_mfh_record(
        &self,
        envelope: ObuEnvelope<'_>,
        sequence: &SequenceHeader,
        mfh_id: MfhId,
    ) -> Result<&MultiFrameHeaderRecord> {
        self.mfh
            .resolve_for_frame(
                mfh_id,
                sequence,
                envelope.header.embedded_layer_id,
                envelope.header.temporal_layer_id,
            )
            .map_err(|error| match error {
                MfhResolveError::Unavailable => unsupported_feature_at(
                    "multi_frame_header_unavailable",
                    envelope.offset,
                    "frame references a multi-frame header that is not available in-band",
                    "7.3.8.7",
                ),
                MfhResolveError::SequenceMismatch => unsupported_feature_at(
                    "multi_frame_header_sequence_mismatch",
                    envelope.offset,
                    "referenced multi-frame header resolves to a different sequence header",
                    "7.3.8.7",
                ),
                MfhResolveError::LayerDependency => unsupported_feature_at(
                    "multi_frame_header_layer_dependency",
                    envelope.offset,
                    "referenced multi-frame header violates the active layer dependency maps",
                    "7.3.8.7",
                ),
            })
    }

    pub(crate) fn prepare_frame(
        &mut self,
        envelope: ObuEnvelope<'_>,
        core: &FrameHeaderCore,
        sequence: &SequenceHeader,
        first_picture_in_tu: bool,
        frame_index: Option<usize>,
    ) -> Result<Option<FrameUserQmLevels>> {
        let (Some(immediate_output), Some(implicit_output)) =
            (core.immediate_output_frame, core.implicit_output_frame)
        else {
            return Err(DecodeHeaderStateError::MissingFrameOutputClassification.into());
        };
        if !immediate_output && !implicit_output && self.brt_count == BrtCount::Multiple {
            let offset = self
                .second_brt_offset
                .ok_or(DecodeHeaderStateError::MissingBufferRemovalTimingOffset)?;
            return Err(DecodeError::MalformedSource {
                issue: DecodeSourceIssue::frame_unit_conformance(
                    offset,
                    frame_index,
                    "7.3.4",
                    "a coded non-output frame unit may contain at most one buffer removal timing OBU"
                        .to_owned(),
                ),
            });
        }
        let starts_cvs = first_picture_in_tu
            && (sequence.general.single_picture_header_flag
                || matches!(
                    envelope.header.obu_type,
                    ObuType::ClosedLoopKey | ObuType::OpenLoopKey
                ));
        if starts_cvs {
            if envelope.header.obu_type == ObuType::ClosedLoopKey {
                self.local_lcr_in_cvs = self.local_lcr_tu == Some(self.tu_index);
            }
            self.validate_annex_a_lcr(envelope, sequence)?;
            self.qm.reset_for_key();
            let _ = self.ci.on_frame(
                envelope.header.embedded_layer_id,
                true,
                sequence,
                self.tu_index,
            );
            self.metadata.prune_before_tu(self.tu_index);
        } else if !self.ci.on_frame(
            envelope.header.embedded_layer_id,
            false,
            sequence,
            self.tu_index,
        ) {
            return Err(unsupported_feature_at(
                "content_interpretation_changed_in_cvs",
                envelope.offset,
                "content interpretation must remain identical within a coded video sequence",
                "6.14",
            ));
        }
        if !starts_cvs
            && ((envelope.header.obu_type == ObuType::Switch
                && core.restricted_prediction_switch == Some(true))
                || (envelope.header.obu_type == ObuType::RasFrame && core.reached_qm_reset))
        {
            let presence = sequence.general.mlayer_dependency_map.presence_map();
            self.qm
                .reset_for_switch_or_ras(envelope.header.embedded_layer_id, Some(&presence));
        }
        self.validate_frame_qm(envelope, core, sequence)?;
        self.qm.reset_coded_frame_window();
        Ok(self.active_user_qms())
    }

    fn validate_annex_a_lcr(
        &self,
        envelope: ObuEnvelope<'_>,
        sequence: &SequenceHeader,
    ) -> Result<()> {
        let profile = sequence.general.seq_profile_idc.get();
        let has_global_lcr = sequence.general.seq_lcr_id.get() != 0
            && self
                .global_lcr_xlayers
                .get(usize::from(sequence.general.seq_lcr_id.get()))
                .copied()
                .flatten()
                .is_some_and(|map| {
                    (map & (1u32 << u32::from(envelope.header.extended_layer_id.get()))) != 0
                });
        if !annex_a_lcr_satisfied(
            profile,
            sequence.general.max_mlayer_id.get(),
            self.local_lcr_in_cvs,
            has_global_lcr,
        ) {
            return Err(DecodeError::MalformedSource {
                issue: DecodeSourceIssue::sequence_header_conformance(
                    envelope.offset,
                    "A.2",
                    format!(
                        "Annex A Table A.4: profile {profile} with max_mlayer_id {} requires an active layer configuration record",
                        sequence.general.max_mlayer_id.get()
                    ),
                ),
            });
        }
        Ok(())
    }

    pub(crate) fn finish_frame(&mut self, mlayer: EmbeddedLayerId) -> FrameOutputEffects {
        let effects = FrameOutputEffects {
            content_interpretation: self.ci.effective(mlayer),
            atlas: Vec::new(),
            metadata: self.metadata.snapshot_and_expire(mlayer),
        };
        self.brt_count = BrtCount::None;
        self.second_brt_offset = None;
        effects
    }

    fn check_layer_bounds(
        envelope: ObuEnvelope<'_>,
        sequence: &SequenceHeader,
        label: &str,
        check_tlayer: bool,
    ) -> Result<()> {
        if envelope.header.embedded_layer_id > sequence.general.max_mlayer_id {
            return Err(DecodeError::MalformedSource {
                issue: DecodeSourceIssue::frame_header_conformance(
                    envelope.offset,
                    None,
                    "6.2.2",
                    format!(
                        "{label} mlayer_id {} exceeds max_mlayer_id {}",
                        envelope.header.embedded_layer_id.get(),
                        sequence.general.max_mlayer_id.get()
                    ),
                ),
            });
        }
        if check_tlayer && envelope.header.temporal_layer_id > sequence.general.max_tlayer_id {
            return Err(DecodeError::MalformedSource {
                issue: DecodeSourceIssue::frame_header_conformance(
                    envelope.offset,
                    None,
                    "6.2.2",
                    format!(
                        "{label} temporal_layer_id {} exceeds max_tlayer_id {}",
                        envelope.header.temporal_layer_id.get(),
                        sequence.general.max_tlayer_id.get()
                    ),
                ),
            });
        }
        Ok(())
    }

    fn observe_mfh(&mut self, envelope: ObuEnvelope<'_>, sequence: &SequenceHeader) -> Result<()> {
        Self::check_layer_bounds(envelope, sequence, "OBU", true)?;
        let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
        let mfh = parse_multi_frame_header(&mut reader).map_err(|_| {
            unsupported_feature_at(
                "multi_frame_header_parse",
                envelope.offset,
                "decode requires a complete multi-frame header OBU",
                "5.7",
            )
        })?;
        finish(&mut reader, envelope, "multi_frame_header_tail", "5.7")?;
        if !mfh.mfh_id_in_range() || !mfh.seq_header_id_in_range() {
            return Err(unsupported_feature_at(
                "multi_frame_header_id_range",
                envelope.offset,
                "multi-frame and sequence-header ids must be in range",
                "6.7",
            ));
        }
        if mfh.mfh_seq_header_id != u32::from(sequence.general.seq_header_id.get()) {
            return Err(unsupported_feature_at(
                "multi_frame_header_sequence_unavailable",
                envelope.offset,
                "the referenced sequence header is not active in the selected decode layer",
                "7.3.8.6",
            ));
        }
        if self.mfh.save_from_obu(&envelope, &mfh).is_none() {
            return Err(unsupported_feature_at(
                "multi_frame_header_id_range",
                envelope.offset,
                "multi-frame header id does not fit the runtime slot index",
                "6.7",
            ));
        }
        Ok(())
    }

    fn observe_qm(&mut self, envelope: ObuEnvelope<'_>, sequence: &SequenceHeader) -> Result<()> {
        Self::check_layer_bounds(envelope, sequence, "quantizer matrix", true)?;
        let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
        let qm = parse_quantizer_matrix(&mut reader).map_err(|_| {
            unsupported_feature_at(
                "quantizer_matrix_parse",
                envelope.offset,
                "decode requires a complete quantizer matrix OBU",
                "5.13",
            )
        })?;
        finish(&mut reader, envelope, "quantizer_matrix_tail", "5.13")?;
        if let Some(violation) = self.qm.check_observe(&qm) {
            return Err(match violation {
                QmObserveViolation::DuplicateResetBetweenFrames => unsupported_feature_at(
                    "quantizer_matrix_duplicate_reset",
                    envelope.offset,
                    "a reset QM OBU must be first between coded frames",
                    "6.12",
                ),
                QmObserveViolation::DuplicateLevelBetweenFrames { .. } => unsupported_feature_at(
                    "quantizer_matrix_duplicate_level",
                    envelope.offset,
                    "a quantizer matrix level was specified twice between coded frames",
                    "6.12",
                ),
            });
        }
        self.qm.apply_qm(
            envelope.header.embedded_layer_id,
            envelope.header.temporal_layer_id,
            &qm,
            || None,
            build_user_qm_level,
        );
        Ok(())
    }

    fn observe_ci(&mut self, envelope: ObuEnvelope<'_>, sequence: &SequenceHeader) -> Result<()> {
        Self::check_layer_bounds(envelope, sequence, "content interpretation", false)?;
        let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
        let content = parse_content_interpretation(&mut reader).map_err(|_| {
            unsupported_feature_at(
                "content_interpretation_parse",
                envelope.offset,
                "decode requires a complete content interpretation OBU",
                "5.15",
            )
        })?;
        finish(&mut reader, envelope, "content_interpretation_tail", "5.15")?;
        if !self
            .ci
            .observe_in_tu(envelope.header.embedded_layer_id, content)
        {
            return Err(unsupported_feature_at(
                "content_interpretation_changed_in_temporal_unit",
                envelope.offset,
                "content interpretation must remain identical within an embedded layer and coded video sequence",
                "6.14",
            ));
        }
        Ok(())
    }

    fn observe_ops(&mut self, envelope: ObuEnvelope<'_>) -> Result<()> {
        let ops = parse_ops_obu(envelope)?;
        self.apply_ops_record(&ops);
        Ok(())
    }

    fn observe_brt(&mut self, envelope: ObuEnvelope<'_>) -> Result<()> {
        let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
        let brt = parse_buffer_removal_timing(&mut reader)
            .map_err(|error| malformed_obu_payload(envelope, "5.12", error))?;
        finish_obu_payload(
            &mut reader,
            envelope.payload,
            envelope.header.obu_type.is_extensible_obu(),
        )
        .map_err(|error| malformed_obu_payload(envelope, "5.12", error))?;
        if let Some((ops_id, ops_count)) = brt.ops_reference() {
            let lookup = |xlayer: ExtendedLayerId| {
                self.ops_counts
                    .get(usize::from(xlayer.get()))
                    .and_then(|row| row.get(usize::from(ops_id)))
                    .copied()
                    .filter(|&count| count != 0)
            };
            let available =
                lookup(envelope.header.extended_layer_id).or_else(|| lookup(GLOBAL_XLAYER_ID));
            if available != Some(ops_count) {
                return Err(unsupported_feature_at(
                    "buffer_removal_timing_ops_unavailable",
                    envelope.offset,
                    "BRT operating point id/count does not match an available OPS",
                    "6.11",
                ));
            }
        }
        match self.brt_count {
            BrtCount::None => self.brt_count = BrtCount::One,
            BrtCount::One => {
                self.brt_count = BrtCount::Multiple;
                self.second_brt_offset = Some(envelope.offset);
            }
            BrtCount::Multiple => {}
        }
        Ok(())
    }

    fn observe_metadata(&mut self, envelope: ObuEnvelope<'_>, expected_suffix: bool) -> Result<()> {
        let xlayer = envelope.header.extended_layer_id;
        parse_metadata_obu(envelope, expected_suffix, |action| {
            self.apply_metadata_action(xlayer, action);
        })
    }

    pub(crate) fn apply_metadata_action(
        &mut self,
        source_xlayer: ExtendedLayerId,
        action: MetadataAction,
    ) {
        self.metadata
            .apply_for_xlayer(self.active_xlayer, source_xlayer, action, self.tu_index);
    }

    fn validate_frame_qm(
        &self,
        envelope: ObuEnvelope<'_>,
        core: &FrameHeaderCore,
        sequence: &SequenceHeader,
    ) -> Result<()> {
        let Some(setup) = core.setup_qm_params.filter(|setup| setup.using_qmatrix) else {
            return Ok(());
        };
        let mut first = None;
        self.qm.check_frame_qm_refs(
            &setup,
            sequence,
            envelope.header.embedded_layer_id,
            envelope.header.temporal_layer_id,
            false,
            |v| {
                if first.is_none() {
                    first = Some(v);
                }
            },
        );
        if let Some(violation) = first {
            return Err(match violation {
                FrameQmViolation::PlaneCountMismatch { .. } => unsupported_feature_at(
                    "quantizer_matrix_plane_count",
                    envelope.offset,
                    "referenced QM plane count differs from the active sequence",
                    "6.17.6.2",
                ),
                FrameQmViolation::MlayerDependencyMissing { .. } => unsupported_feature_at(
                    "quantizer_matrix_mlayer_dependency",
                    envelope.offset,
                    "referenced QM level violates MLayerDependencyMap",
                    "6.17.6.2",
                ),
                FrameQmViolation::TlayerDependencyMissing { .. } => unsupported_feature_at(
                    "quantizer_matrix_tlayer_dependency",
                    envelope.offset,
                    "referenced QM level violates TLayerDependencyMap",
                    "6.17.6.2",
                ),
                FrameQmViolation::LevelUnavailable { .. } => return Ok(()),
            });
        }
        Ok(())
    }

    fn active_user_qms(&self) -> Option<FrameUserQmLevels> {
        let levels = std::array::from_fn(|index| {
            self.qm.slots[index]
                .as_ref()
                .and_then(|slot| slot.payload.clone())
        });
        levels.iter().any(Option::is_some).then(|| Arc::new(levels))
    }
}

fn build_user_qm_level(level: &QuantizerMatrixLevel) -> Option<FrameUserQmLevel> {
    let matrices = level.matrices.as_ref()?;
    let mut transforms: [[Option<QmUserPlane>; 3]; 3] =
        std::array::from_fn(|_| std::array::from_fn(|_| None));
    for matrix in matrices {
        let transform = match matrix.transform {
            FundamentalQmTransform::Tx8x8 => 0,
            FundamentalQmTransform::Tx8x4 => 1,
            FundamentalQmTransform::Tx4x8 => 2,
        };
        for (plane, values) in matrix.planes.iter().enumerate() {
            if let Some(target) = transforms[transform].get_mut(plane) {
                *target = Some(QmUserPlane {
                    width: usize::from(values.width),
                    height: usize::from(values.height),
                    values: Arc::from(values.values.clone()),
                });
            }
        }
    }
    Some(FrameUserQmLevel { transforms })
}

pub(crate) fn parse_validated_lcr(envelope: ObuEnvelope<'_>) -> Result<LayerConfigurationRecord> {
    let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
    let record = parse_layer_config_record(&mut reader, envelope.header.extended_layer_id)
        .map_err(|_| {
            unsupported_feature_at(
                "layer_config_record_parse",
                envelope.offset,
                "decode requires a complete layer configuration record OBU",
                "5.8",
            )
        })?;
    finish(&mut reader, envelope, "layer_config_record_tail", "5.8")?;
    let mut first = None;
    validate_lcr_record(&record, |v| {
        if first.is_none() {
            first = Some(v);
        }
    });
    if let Some(violation) = first {
        return Err(match violation {
            LcrViolation::GlobalIdOutOfRange(id) => DecodeError::MalformedSource {
                issue: DecodeSourceIssue::sequence_header_conformance(
                    envelope.offset,
                    "6.8.2",
                    format!("global LCR lcr_global_config_record_id {id} must be in 1..=7"),
                ),
            },
            LcrViolation::GlobalXLayerMapInvalid(_) => DecodeError::MalformedSource {
                issue: DecodeSourceIssue::sequence_header_conformance(
                    envelope.offset,
                    "6.8.2",
                    "global LCR lcr_xlayer_map must be in 1..=(1 << 31) - 1".to_owned(),
                ),
            },
            LcrViolation::LocalIdZero => DecodeError::MalformedSource {
                issue: DecodeSourceIssue::obu_payload_parse(
                    envelope.offset,
                    "6.8.3",
                    "lcr_local_id must be in 1..=7".to_owned(),
                ),
            },
        });
    }
    Ok(record)
}

pub(crate) fn parse_ops_obu(envelope: ObuEnvelope<'_>) -> Result<OperatingPointSet> {
    let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
    let ops = parse_operating_point_set(&mut reader, envelope.header.extended_layer_id).map_err(
        |_| {
            unsupported_feature_at(
                "operating_point_set_parse",
                envelope.offset,
                "BRT resolution requires a complete operating point set OBU",
                "5.10",
            )
        },
    )?;
    finish(&mut reader, envelope, "operating_point_set_tail", "5.10")?;
    Ok(ops)
}

pub(crate) fn parse_metadata_obu(
    envelope: ObuEnvelope<'_>,
    expected_suffix: bool,
    mut on_action: impl FnMut(MetadataAction),
) -> Result<()> {
    let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
    let source_mlayer = envelope.header.embedded_layer_id;
    match envelope.header.obu_type {
        ObuType::MetadataShort => {
            let short =
                parse_metadata_short(&mut reader, envelope.payload.len()).map_err(|_| {
                    unsupported_feature_at(
                        "metadata_short_parse",
                        envelope.offset,
                        "decode requires a complete metadata short OBU",
                        "5.17.2",
                    )
                })?;
            if short.metadata_is_suffix != expected_suffix {
                return Err(metadata_order_error(envelope, expected_suffix));
            }
            finish(&mut reader, envelope, "metadata_short_tail", "5.17.2")?;
            if short.muh_cancel_flag {
                on_action(MetadataAction::Cancel(short.metadata_type));
            } else if let Some(unit) = short.unit {
                on_action(MetadataAction::Store {
                    layer_idc: short.muh_layer_idc,
                    persistence_idc: short.muh_persistence_idc,
                    source_mlayer,
                    xlayer_map: None,
                    mlayer_maps: Vec::new(),
                    unit,
                });
            }
        }
        ObuType::MetadataGroup => {
            let group = parse_metadata_group(&mut reader, envelope.header.extended_layer_id)
                .map_err(|_| {
                    unsupported_feature_at(
                        "metadata_group_parse",
                        envelope.offset,
                        "decode requires a complete metadata group OBU",
                        "5.17.3",
                    )
                })?;
            if group.metadata_is_suffix != expected_suffix {
                return Err(metadata_order_error(envelope, expected_suffix));
            }
            finish(&mut reader, envelope, "metadata_group_tail", "5.17.3")?;
            for group_unit in group.units {
                if group_unit.muh_cancel_flag {
                    on_action(MetadataAction::Cancel(group_unit.metadata_type));
                } else if let (Some(layer_idc), Some(persistence_idc), Some(unit)) = (
                    group_unit.muh_layer_idc,
                    group_unit.muh_persistence_idc,
                    group_unit.unit,
                ) {
                    on_action(MetadataAction::Store {
                        layer_idc,
                        persistence_idc,
                        source_mlayer,
                        xlayer_map: group_unit.muh_xlayer_map,
                        mlayer_maps: group_unit.muh_mlayer_maps,
                        unit,
                    });
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn finish(
    reader: &mut BitReader<'_>,
    envelope: ObuEnvelope<'_>,
    reason: &'static str,
    spec: &'static str,
) -> Result<()> {
    finish_obu_payload(
        reader,
        envelope.payload,
        envelope.header.obu_type.is_extensible_obu(),
    )
    .map_err(|_| {
        unsupported_feature_at(
            reason,
            envelope.offset,
            "output-effect OBU has a malformed payload tail",
            spec,
        )
    })
}

fn malformed_obu_payload(
    envelope: ObuEnvelope<'_>,
    spec: &'static str,
    error: impl core::fmt::Display,
) -> DecodeError {
    DecodeError::MalformedSource {
        issue: DecodeSourceIssue::obu_payload_parse(envelope.offset, spec, error.to_string()),
    }
}

fn metadata_order_error(envelope: ObuEnvelope<'_>, expected_suffix: bool) -> crate::DecodeError {
    unsupported_feature_at(
        "metadata_prefix_suffix_order",
        envelope.offset,
        if expected_suffix {
            "metadata following frame data must signal metadata_is_suffix equal to 1"
        } else {
            "metadata preceding frame data must signal metadata_is_suffix equal to 0"
        },
        "7.3.3",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::headers::buffer_removal_timing::BufferRemovalTiming;
    use splot_core::headers::metadata::{MetadataHdrCll, MetadataPayload, MetadataType};
    use splot_core::hls_state::ancillary::{
        METADATA_LAYER_CURRENT, METADATA_LAYER_GLOBAL, METADATA_LAYER_VALUES, MetadataPersistence,
        QmSlotRecord,
    };
    use splot_core::obu::ObuHeader;
    use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
    use splot_core::types::TemporalLayerId;
    use splot_core::write::{BitWriter, write_buffer_removal_timing};

    const STANDALONE_OLK_FIXTURE: &[u8] =
        include_bytes!("../../../../tests/conformance/vectors/valid/syn-standalone-olk-64x64.ivf");

    fn content(scan_type: u8) -> ContentInterpretation {
        let payload = [scan_type << 6];
        parse_content_interpretation(&mut BitReader::new(&payload, ByteOffset::new(0))).unwrap()
    }

    fn brt_bytes(br_time: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        write_buffer_removal_timing(&mut w, &BufferRemovalTiming::ExtendedLayer { br_time })
            .unwrap();
        let rem = w.bit_len() % 8;
        w.write_trailing_bits(if rem == 0 { 8 } else { 8 - rem })
            .unwrap();
        w.into_bytes()
    }

    fn brt_env(payload: &[u8], offset: u64) -> ObuEnvelope<'_> {
        ObuEnvelope {
            offset: ByteOffset::new(offset),
            size: (payload.len() + 1) as u32,
            header: ObuHeader {
                has_header_extension: false,
                obu_type: ObuType::BufferRemovalTiming,
                temporal_layer_id: TemporalLayerId::BASE,
                embedded_layer_id: EmbeddedLayerId::BASE,
                extended_layer_id: ExtendedLayerId::BASE,
                header_size_bytes: 1,
            },
            payload,
        }
    }

    fn olk_frame() -> (ObuEnvelope<'static>, SequenceHeader, FrameHeaderCore) {
        let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(STANDALONE_OLK_FIXTURE) else {
            unreachable!()
        };
        let mut obus = ivf.frames.iter().flat_map(|f| &f.obus);
        let seq_env = obus
            .clone()
            .find(|o| o.header.obu_type == ObuType::SequenceHeader)
            .unwrap();
        let frame_env = obus
            .find(|o| o.header.obu_type == ObuType::OpenLoopKey)
            .unwrap();
        let seq = crate::pipeline::parse_sequence(*seq_env).unwrap();
        let core = crate::pipeline::parse_frame_core(*frame_env, &seq).unwrap();
        (*frame_env, seq, core)
    }

    fn hdr_cll(max_cll: u16) -> MetadataUnit {
        MetadataUnit {
            metadata_type: MetadataType::HdrCll,
            payload_size: 4,
            payload: MetadataPayload::HdrCll(MetadataHdrCll {
                max_cll,
                max_fall: 0,
            }),
        }
    }

    fn collect_clls(units: &[MetadataUnit]) -> Vec<u16> {
        units
            .iter()
            .filter_map(|u| match &u.payload {
                MetadataPayload::HdrCll(cll) => Some(cll.max_cll),
                _ => None,
            })
            .collect()
    }

    fn store_md(
        state: &mut OutputEffectState,
        mlayer: u8,
        layer_idc: u8,
        persistence: u8,
        map: Option<u8>,
        cll: u16,
    ) {
        state.metadata.insert_layer_entry(
            layer_idc,
            persistence,
            EmbeddedLayerId::from_bits(mlayer),
            map,
            hdr_cll(cll),
            state.tu_index,
        );
    }

    #[test]
    fn brt_classification_duplicate_and_malformed_cases() {
        let (env, seq, base_core) = olk_frame();
        let (first, second) = (brt_bytes(0), brt_bytes(1));
        for (imm, imp, send_second, expected_count) in [
            (true, false, true, BrtCount::Multiple),
            (false, true, true, BrtCount::Multiple),
            (false, false, false, BrtCount::One),
        ] {
            let mut s = OutputEffectState::new();
            s.observe_brt(brt_env(&first, 10)).unwrap();
            if send_second {
                s.observe_brt(brt_env(&second, 20)).unwrap();
            }
            let mut core = base_core.clone();
            (core.immediate_output_frame, core.implicit_output_frame) = (Some(imm), Some(imp));
            s.prepare_frame(env, &core, &seq, false, Some(4)).unwrap();
            assert_eq!(s.brt_count, expected_count);
            let _ = s.finish_frame(EmbeddedLayerId::BASE);
            assert_eq!((s.brt_count, s.second_brt_offset), (BrtCount::None, None));
        }

        let mut dup = OutputEffectState::new();
        dup.observe_brt(brt_env(&first, 10)).unwrap();
        dup.observe_brt(brt_env(&second, 20)).unwrap();
        store_md(&mut dup, 0, METADATA_LAYER_CURRENT, 1, None, 10);
        let mut core = base_core.clone();
        (core.immediate_output_frame, core.implicit_output_frame) = (Some(false), Some(false));
        let err = dup.prepare_frame(env, &core, &seq, true, Some(7));
        assert!(matches!(
            &err,
            Err(DecodeError::MalformedSource { issue })
                if issue.spec_section() == Some("7.3.4")
                    && issue.offset() == Some(ByteOffset::new(20))
                    && issue.frame_index() == Some(7)
        ));
        assert_eq!(dup.metadata.len(), 1);

        let mut missing = base_core;
        missing.implicit_output_frame = None;
        assert!(matches!(
            OutputEffectState::new().prepare_frame(env, &missing, &seq, false, Some(8)),
            Err(DecodeError::HeaderState {
                source: DecodeHeaderStateError::MissingFrameOutputClassification
            })
        ));

        let mut bad_tail = first.clone();
        bad_tail.push(0x80);
        for (payload, offset) in [(&first[..0], 30u64), (bad_tail.as_slice(), 40)] {
            let mut s = OutputEffectState::new();
            let err = s.observe_brt(brt_env(payload, offset));
            assert!(matches!(
                err,
                Err(DecodeError::MalformedSource { issue })
                    if issue.spec_section() == Some("5.12")
                        && issue.offset() == Some(ByteOffset::new(offset))
            ));
            assert_eq!(s.brt_count, BrtCount::None);
        }
    }

    #[test]
    fn metadata_persistence_cancel_scoping_and_cvs_pruning() {
        let mut s = OutputEffectState::new();
        store_md(&mut s, 0, METADATA_LAYER_GLOBAL, 0, None, 10);
        store_md(&mut s, 0, METADATA_LAYER_CURRENT, 1, None, 20);
        store_md(&mut s, 0, METADATA_LAYER_GLOBAL, 0, None, 30);
        assert_eq!(s.metadata.len(), 2);
        s.apply_metadata_action(
            ExtendedLayerId::BASE,
            MetadataAction::Cancel(MetadataType::HdrCll),
        );
        assert_eq!(s.metadata.len(), 1);
        assert_eq!(
            s.metadata.items()[0].persistence,
            MetadataPersistence::Global
        );

        let mut s = OutputEffectState::new();
        store_md(&mut s, 0, METADATA_LAYER_CURRENT, 1, None, 10);
        store_md(&mut s, 0, METADATA_LAYER_CURRENT, 1, None, 20);
        store_md(&mut s, 0, METADATA_LAYER_CURRENT, 3, None, 30);
        store_md(&mut s, 1, METADATA_LAYER_CURRENT, 3, None, 50);
        assert_eq!(s.metadata.len(), 2);
        s.apply_metadata_action(
            ExtendedLayerId::BASE,
            MetadataAction::Cancel(MetadataType::HdrCll),
        );
        assert!(s.metadata.is_empty());

        let mut s = OutputEffectState::new();
        store_md(&mut s, 0, METADATA_LAYER_GLOBAL, 0, None, 10);
        store_md(&mut s, 0, METADATA_LAYER_CURRENT, 1, None, 20);
        store_md(&mut s, 1, METADATA_LAYER_CURRENT, 2, None, 30);
        store_md(&mut s, 0, METADATA_LAYER_VALUES, 1, Some(0b01), 40);
        store_md(&mut s, 1, METADATA_LAYER_VALUES, 2, Some(0b10), 50);
        assert_eq!(
            collect_clls(&s.finish_frame(EmbeddedLayerId::BASE).metadata),
            vec![10, 20, 40]
        );
        assert_eq!(
            collect_clls(&s.finish_frame(EmbeddedLayerId::from_bits(1)).metadata),
            vec![10, 30, 50]
        );
        assert_eq!(
            collect_clls(&s.finish_frame(EmbeddedLayerId::from_bits(1)).metadata),
            vec![10]
        );

        let (env, seq, core) = olk_frame();
        let mut s = OutputEffectState::new();
        store_md(&mut s, 0, METADATA_LAYER_GLOBAL, 1, None, 10);
        s.begin_temporal_unit();
        store_md(&mut s, 0, METADATA_LAYER_CURRENT, 1, None, 20);
        s.prepare_frame(env, &core, &seq, true, None).unwrap();
        assert_eq!(s.metadata.len(), 1);
    }

    #[test]
    fn ci_scoping_mfh_qm_dependencies_switch_reset_and_annex_a_lcr() {
        let (mut env, mut seq, mut core) = olk_frame();
        let (ci0, ci1) = (content(0), content(1));
        let mut s = OutputEffectState::new();
        s.ci.active = [Some(ci0), Some(ci1), None, None, None, None, None, None];
        s.ci.in_current_tu[0] = Some(ci1);
        assert!(matches!(
            s.prepare_frame(env, &core, &seq, false, None),
            Err(DecodeError::UnsupportedFeature { unsupported })
                if unsupported.reason() == "content_interpretation_changed_in_cvs"
        ));
        s.ci.in_current_tu = [None, Some(ci1), None, None, None, None, None, None];
        let mut ml1_env = env;
        ml1_env.header.embedded_layer_id = EmbeddedLayerId::from_bits(1);
        s.prepare_frame(ml1_env, &core, &seq, false, None).unwrap();
        assert_eq!(
            s.finish_frame(EmbeddedLayerId::BASE).content_interpretation,
            Some(ci0)
        );
        assert_eq!(
            s.finish_frame(EmbeddedLayerId::from_bits(1))
                .content_interpretation,
            Some(ci1)
        );

        let sparse_obu: &[u8] = include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-tlayer4-sparse-dependencies.obu"
        );
        let seq_obu = splot_core::annexb::parse_annex_b_obus(sparse_obu)
            .unwrap()
            .into_iter()
            .find(|o| o.header.obu_type == ObuType::SequenceHeader)
            .unwrap();
        let sparse_seq = splot_core::headers::sequence::parse_sequence_header(&mut BitReader::new(
            seq_obu.payload,
            seq_obu.payload_offset(),
        ))
        .unwrap();
        let mfh_id = MfhId::from_raw(1);
        s.mfh.insert(MultiFrameHeaderRecord {
            mfh_id,
            mfh_seq_header_id: sparse_seq.general.seq_header_id,
            mfh_tlayer_id: TemporalLayerId::from_bits(1),
            mfh_mlayer_id: EmbeddedLayerId::BASE,
            mfh_frame_size: None,
            mfh_seg_info_present_flag: false,
            mfh_ext_seg_flag: None,
            mfh_allow_seg_info_change: None,
            mfh_segment_info: None,
            mfh_deblocking_filter_update: false,
            mfh_apply_deblocking_filter: [false; 4],
            offset: ByteOffset::new(0),
        });
        env.header.temporal_layer_id = TemporalLayerId::from_bits(1);
        assert!(s.resolve_mfh_record(env, &sparse_seq, mfh_id).is_ok());
        env.header.temporal_layer_id = TemporalLayerId::from_bits(2);
        assert!(matches!(
            s.resolve_mfh_record(env, &sparse_seq, mfh_id),
            Err(DecodeError::UnsupportedFeature { unsupported })
                if unsupported.reason() == "multi_frame_header_layer_dependency"
        ));

        s.qm.slots[2] = Some(QmSlotRecord {
            mlayer_id: Some(0),
            tlayer_id: Some(1),
            data_present: false,
            num_planes: 3,
            payload: None,
        });
        let setup = core.setup_qm_params.as_mut().unwrap();
        setup.using_qmatrix = true;
        setup.pic_qm_num_minus_1 = 0;
        (
            setup.levels[0].qm_y,
            setup.levels[0].qm_u,
            setup.levels[0].qm_v,
        ) = (2, 2, 2);
        env.header.temporal_layer_id = TemporalLayerId::from_bits(1);
        assert!(s.validate_frame_qm(env, &core, &sparse_seq).is_ok());
        env.header.temporal_layer_id = TemporalLayerId::from_bits(2);
        assert!(matches!(
            s.validate_frame_qm(env, &core, &sparse_seq),
            Err(DecodeError::UnsupportedFeature { unsupported })
                if unsupported.reason() == "quantizer_matrix_tlayer_dependency"
        ));

        seq.general.max_mlayer_id = EmbeddedLayerId::from_bits(1);
        seq.general.mlayer_dependency_map =
            splot_core::headers::sequence::MLayerDependencyMap::default_for(
                EmbeddedLayerId::from_bits(1),
            );
        let mk_slot = |m| {
            Some(QmSlotRecord {
                mlayer_id: Some(m),
                tlayer_id: Some(0),
                data_present: false,
                num_planes: 3,
                payload: None,
            })
        };
        let presence = seq.general.mlayer_dependency_map.presence_map();
        s.qm.slots[0] = mk_slot(0);
        s.qm.slots[1] = mk_slot(1);
        s.qm.qm_protected = 0;
        s.qm.reset_for_switch_or_ras(EmbeddedLayerId::from_bits(1), Some(&presence));
        assert!(s.qm.slots[0].is_some() && s.qm.slots[1].is_none());
        s.qm.slots[0] = mk_slot(0);
        s.qm.slots[1] = mk_slot(1);
        s.qm.reset_for_switch_or_ras(EmbeddedLayerId::BASE, Some(&presence));
        assert!(s.qm.slots[0].is_none() && s.qm.slots[1].is_none());

        let mlayer_obu: &[u8] = include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-mlayer2-crossref-8bit.obu"
        );
        let obus = splot_core::annexb::parse_annex_b_obus(mlayer_obu).unwrap();
        let lcr_obu = obus
            .iter()
            .find(|o| o.header.obu_type == ObuType::LayerConfigurationRecord)
            .copied()
            .unwrap();
        let seq_obu = obus
            .iter()
            .find(|o| o.header.obu_type == ObuType::SequenceHeader)
            .copied()
            .unwrap();
        let frame_obu = obus
            .iter()
            .find(|o| o.header.obu_type == ObuType::ClosedLoopKey)
            .copied()
            .unwrap();
        let mut ml_seq = splot_core::headers::sequence::parse_sequence_header(&mut BitReader::new(
            seq_obu.payload,
            seq_obu.payload_offset(),
        ))
        .unwrap();
        let mut s = OutputEffectState::new();
        ml_seq.general.seq_profile_idc = splot_core::headers::sequence::ProfileIdc::from_bits(1);
        assert!(s.validate_annex_a_lcr(frame_obu, &ml_seq).is_err());
        ml_seq.general.seq_profile_idc = splot_core::headers::sequence::ProfileIdc::from_bits(2);
        ml_seq.general.seq_lcr_id = splot_core::headers::sequence::LcrId::from_bits(1);
        s.global_lcr_xlayers[1] = Some(0b10);
        assert!(s.validate_annex_a_lcr(frame_obu, &ml_seq).is_err());
        s.global_lcr_xlayers[1] = Some(0b01);
        assert!(s.validate_annex_a_lcr(frame_obu, &ml_seq).is_ok());
        s.global_lcr_xlayers[1] = None;
        s.observe_prefix_obu(lcr_obu, &ml_seq).unwrap();
        ml_seq.general.seq_profile_idc = splot_core::headers::sequence::ProfileIdc::from_bits(1);
        assert!(s.validate_annex_a_lcr(frame_obu, &ml_seq).is_ok());
    }
}
