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
    ContentInterpretationState, FrameQmViolation, MetadataAction, MetadataLimitExceeded,
    MetadataPersistence, MetadataScopeStore, MfhResolveError, MfhSlotTable, QmObserveViolation,
    QmSlotTable, metadata_layers,
};
use splot_core::hls_state::lcr::{LcrViolation, annex_a_lcr_satisfied, validate_lcr_record};
use splot_core::obu::finish_obu_payload;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, XLayerSet};
use splot_recon::QmUserPlane;

use super::{PipelineFrameRate, unsupported_feature_at, unsupported_with_spec};
use crate::bitstream::stream_plan::DecodeSourceIssue;
use crate::bitstream::tile_payload::{FrameUserQmLevel, FrameUserQmLevels};
use crate::error::{DecodeError, DecodeHeaderStateError, Result};

pub_structs! {
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct FrameOutputEffects {
        pub(crate) content_interpretation: Option<ContentInterpretation>,
        pub(crate) metadata: Vec<MetadataUnit>, pub(crate) atlas: Vec<crate::AtlasAssociation>,
    }
    pub(crate) struct OutputEffectState {
        mfh: MfhSlotTable, qm: QmSlotTable<Option<FrameUserQmLevel>>, ci: ContentInterpretationState,
        active_xlayer: ExtendedLayerId, local_lcr_tu: Option<u64>, local_lcr_in_cvs: bool,
        global_lcrs: [bool; 8], brt_count: BrtCount, local_ops_counts: [u8; 16],
        pub(super) global_ops_counts: [u8; 16], metadata: MetadataScopeStore, tu_index: u64,
    }
}

pub_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum BrtCount { None, One, Multiple(ByteOffset) }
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
    def_fns! {
        pub(crate) fn frame_rate(&self, fallback: PipelineFrameRate) -> PipelineFrameRate => {
            let Some(timing) = self.content_interpretation.and_then(|c| c.timing_info) else { return fallback };
            let ticks = timing.num_ticks_per_picture_minus_1.map_or(1, |m| m.saturating_add(1));
            let denominator = timing.num_units_in_display_tick.saturating_mul(ticks);
            if denominator == 0 { fallback } else { PipelineFrameRate { numerator: timing.time_scale, denominator } }
        };
        pub(crate) fn validate_for_output(&self) -> Result<()> => {
            if self.content_interpretation.is_some_and(|c| c.reserved_2bit != 0) {
                return Err(unsupported_with_spec("content_interpretation_reserved_bits", None, "content interpretation reserved bits must be zero", "6.14"));
            }
            if self.metadata.iter().any(|u| !type_matches_payload(u.metadata_type, &u.payload)) {
                return Err(unsupported_with_spec("metadata_payload_type", None, "attached metadata payload does not match its metadata_type", "6.16.1"));
            }
            Ok(())
        };
    }
}

impl OutputEffectState {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::new_for_xlayer(ExtendedLayerId::from_bits(0))
    }
    def_fns! {
        pub(crate) fn new_for_xlayer(active_xlayer: ExtendedLayerId) -> Self => Self {
            mfh: MfhSlotTable::default(), qm: QmSlotTable::default(), ci: ContentInterpretationState::default(),
            active_xlayer, local_lcr_tu: None, local_lcr_in_cvs: false, global_lcrs: [false; 8],
            brt_count: BrtCount::None, local_ops_counts: [0; 16], global_ops_counts: [0; 16],
            metadata: MetadataScopeStore::default(), tu_index: 0,
        };
        pub(crate) fn set_tu_index(&mut self, tu_index: u64) => { self.tu_index = tu_index; };
        pub(super) fn note_local_lcr(&mut self) => { self.local_lcr_tu = Some(self.tu_index); self.local_lcr_in_cvs = true; };
        pub(crate) fn apply_global_lcr(&mut self, id: u8, xlayer_map: u32) => {
            if let Some(applies) = self.global_lcrs.get_mut(usize::from(id)) {
                *applies = XLayerSet::from_mask(xlayer_map).contains(self.active_xlayer);
            }
        };
        pub(crate) fn begin_temporal_unit(&mut self) => {
            self.tu_index = self.tu_index.saturating_add(1);
            self.qm.clear_protected();
            self.metadata.expire_no_persistence();
            self.ci.begin_temporal_unit();
        };
        pub(crate) fn observe_prefix_obu(&mut self, env: ObuEnvelope<'_>, seq: &SequenceHeader) -> Result<()> => {
            match env.header.obu_type {
                ObuType::TemporalDelimiter => self.begin_temporal_unit(),
                ObuType::LayerConfigurationRecord => self.note_local_lcr(),
                ObuType::OperatingPointSet => record_ops(&mut self.local_ops_counts, &parse_ops_obu(env)?),
                ObuType::MultiFrameHeader => self.observe_mfh(env, seq)?,
                ObuType::BufferRemovalTiming => self.observe_brt(env)?,
                ObuType::QuantizationMatrix => self.observe_qm(env, seq)?,
                ObuType::ContentInterpretation => self.observe_ci(env, seq)?,
                ObuType::MetadataShort | ObuType::MetadataGroup => self.observe_metadata(env, false)?,
                _ => {}
            }
            Ok(())
        };
        pub(crate) fn observe_suffix_obu(&mut self, env: ObuEnvelope<'_>) -> Result<()> => match env.header.obu_type {
            ObuType::Padding => Ok(()),
            ObuType::MetadataShort | ObuType::MetadataGroup => self.observe_metadata(env, true),
            _ => Err(unsupported_feature_at("output_effect_suffix_order", env.offset, "coded-frame suffixes may contain only suffix metadata and padding", "7.3.3")),
        };
        pub(crate) fn mfh_record(&self, id: MfhId) -> Option<&MultiFrameHeaderRecord> => self.mfh.get(id);
        pub(crate) fn resolve_mfh_record(&self, env: ObuEnvelope<'_>, seq: &SequenceHeader, id: MfhId) -> Result<&MultiFrameHeaderRecord> => {
            self.mfh.resolve_for_frame(id, seq, env.header.embedded_layer_id, env.header.temporal_layer_id).map_err(|err| {
                let (reason, msg) = match err {
                    MfhResolveError::Unavailable => ("multi_frame_header_unavailable", "frame references a multi-frame header that is not available in-band"),
                    MfhResolveError::SequenceMismatch => ("multi_frame_header_sequence_mismatch", "referenced multi-frame header resolves to a different sequence header"),
                    MfhResolveError::LayerDependency => ("multi_frame_header_layer_dependency", "referenced multi-frame header violates the active layer dependency maps"),
                };
                unsupported_feature_at(reason, env.offset, msg, "7.3.8.7")
            })
        };
        pub(crate) fn prepare_frame(&mut self, env: ObuEnvelope<'_>, core: &FrameHeaderCore, seq: &SequenceHeader, first_in_tu: bool, frame_index: Option<usize>) -> Result<Option<FrameUserQmLevels>> => {
            let (Some(imm), Some(imp)) = (core.immediate_output_frame, core.implicit_output_frame) else {
                return Err(DecodeHeaderStateError::MissingFrameOutputClassification.into());
            };
            if !imm && !imp && let BrtCount::Multiple(off) = self.brt_count {
                return Err(DecodeError::MalformedSource {
                    issue: DecodeSourceIssue::frame_unit_conformance(off, frame_index, "7.3.4", "a coded non-output frame unit may contain at most one buffer removal timing OBU".to_owned()),
                });
            }
            let starts_cvs = first_in_tu && (seq.general.single_picture_header_flag || matches!(env.header.obu_type, ObuType::ClosedLoopKey | ObuType::OpenLoopKey));
            if starts_cvs {
                if env.header.obu_type == ObuType::ClosedLoopKey { self.local_lcr_in_cvs = self.local_lcr_tu == Some(self.tu_index); }
                self.validate_annex_a_lcr(env, seq)?;
                self.qm.reset_for_key();
                let _ = self.ci.on_frame(env.header.embedded_layer_id, true, seq, self.tu_index);
                self.metadata.prune_before_tu(self.tu_index);
            } else if !self.ci.on_frame(env.header.embedded_layer_id, false, seq, self.tu_index) {
                return Err(unsupported_feature_at("content_interpretation_changed_in_cvs", env.offset, "content interpretation must remain identical within a coded video sequence", "6.14"));
            }
            if !starts_cvs && ((env.header.obu_type == ObuType::Switch && core.restricted_prediction_switch == Some(true)) || (env.header.obu_type == ObuType::RasFrame && core.reached_qm_reset)) {
                let pres = seq.general.mlayer_dependency_map.presence_map();
                self.qm.reset_for_switch_or_ras(env.header.embedded_layer_id, Some(&pres));
            }
            self.validate_frame_qm(env, core, seq)?;
            self.qm.reset_coded_frame_window();
            Ok(self.active_user_qms())
        };
        fn validate_annex_a_lcr(&self, env: ObuEnvelope<'_>, seq: &SequenceHeader) -> Result<()> => {
            let (profile, id) = (seq.general.seq_profile_idc.get(), seq.general.seq_lcr_id.get());
            let has_global = id != 0 && self.global_lcrs.get(usize::from(id)) == Some(&true);
            if !annex_a_lcr_satisfied(profile, seq.general.max_mlayer_id.get(), self.local_lcr_in_cvs, has_global) {
                return Err(DecodeError::MalformedSource {
                    issue: DecodeSourceIssue::sequence_header_conformance(env.offset, "A.2", format!("Annex A Table A.4: profile {profile} with max_mlayer_id {} requires an active layer configuration record", seq.general.max_mlayer_id.get())),
                });
            }
            Ok(())
        };
        pub(crate) fn finish_frame(&mut self, mlayer: EmbeddedLayerId) -> FrameOutputEffects => {
            let eff = FrameOutputEffects { content_interpretation: self.ci.effective(mlayer), atlas: Vec::new(), metadata: self.metadata.snapshot_and_expire(mlayer) };
            self.brt_count = BrtCount::None;
            eff
        };
        pub(super) fn check_layer_bounds(env: ObuEnvelope<'_>, seq: &SequenceHeader, label: &str, check_t: bool) -> Result<()> => {
            let err = |msg| DecodeError::MalformedSource { issue: DecodeSourceIssue::frame_header_conformance(env.offset, None, "6.2.2", msg) };
            if env.header.embedded_layer_id > seq.general.max_mlayer_id {
                return Err(err(format!("{label} mlayer_id {} exceeds max_mlayer_id {}", env.header.embedded_layer_id.get(), seq.general.max_mlayer_id.get())));
            }
            if check_t && env.header.temporal_layer_id > seq.general.max_tlayer_id {
                return Err(err(format!("{label} temporal_layer_id {} exceeds max_tlayer_id {}", env.header.temporal_layer_id.get(), seq.general.max_tlayer_id.get())));
            }
            Ok(())
        };
        fn observe_mfh(&mut self, env: ObuEnvelope<'_>, seq: &SequenceHeader) -> Result<()> => {
            Self::check_layer_bounds(env, seq, "OBU", true)?;
            let mfh = parse_obu_checked(env, parse_multi_frame_header, "multi_frame_header_parse", "multi_frame_header_tail", "decode requires a complete multi-frame header OBU", "5.7")?;
            if !mfh.mfh_id_in_range() || !mfh.seq_header_id_in_range() {
                return Err(unsupported_feature_at("multi_frame_header_id_range", env.offset, "multi-frame and sequence-header ids must be in range", "6.7"));
            }
            if mfh.mfh_seq_header_id != u32::from(seq.general.seq_header_id.get()) {
                return Err(unsupported_feature_at("multi_frame_header_sequence_unavailable", env.offset, "the referenced sequence header is not active in the selected decode layer", "7.3.8.6"));
            }
            if self.mfh.save_from_obu(&env, &mfh).is_none() {
                return Err(unsupported_feature_at("multi_frame_header_id_range", env.offset, "multi-frame header id does not fit the runtime slot index", "6.7"));
            }
            Ok(())
        };
        fn observe_qm(&mut self, env: ObuEnvelope<'_>, seq: &SequenceHeader) -> Result<()> => {
            Self::check_layer_bounds(env, seq, "quantizer matrix", true)?;
            let qm = parse_obu_checked(env, parse_quantizer_matrix, "quantizer_matrix_parse", "quantizer_matrix_tail", "decode requires a complete quantizer matrix OBU", "5.13")?;
            if let Some(v) = self.qm.check_observe(&qm) {
                let (reason, msg) = match v {
                    QmObserveViolation::DuplicateResetBetweenFrames => ("quantizer_matrix_duplicate_reset", "a reset QM OBU must be first between coded frames"),
                    QmObserveViolation::DuplicateLevelBetweenFrames { .. } => ("quantizer_matrix_duplicate_level", "a quantizer matrix level was specified twice between coded frames"),
                };
                return Err(unsupported_feature_at(reason, env.offset, msg, "6.12"));
            }
            self.qm.apply_qm(env.header.embedded_layer_id, env.header.temporal_layer_id, &qm, || None, build_user_qm_level);
            Ok(())
        };
        fn observe_ci(&mut self, env: ObuEnvelope<'_>, seq: &SequenceHeader) -> Result<()> => {
            Self::check_layer_bounds(env, seq, "content interpretation", false)?;
            let content = parse_obu_checked(env, parse_content_interpretation, "content_interpretation_parse", "content_interpretation_tail", "decode requires a complete content interpretation OBU", "5.15")?;
            if !self.ci.observe_in_tu(env.header.embedded_layer_id, content) {
                return Err(unsupported_feature_at("content_interpretation_changed_in_temporal_unit", env.offset, "content interpretation must remain identical within an embedded layer and coded video sequence", "6.14"));
            }
            Ok(())
        };
        fn observe_brt(&mut self, env: ObuEnvelope<'_>) -> Result<()> => {
            let mut reader = BitReader::new(env.payload, env.payload_offset());
            let brt = parse_buffer_removal_timing(&mut reader).map_err(|e| malformed_obu_payload(env, "5.12", e))?;
            finish_obu_payload(&mut reader, env.payload, env.header.obu_type.is_extensible_obu()).map_err(|e| malformed_obu_payload(env, "5.12", e))?;
            if let Some((ops_id, ops_count)) = brt.ops_reference() {
                let avail = [&self.local_ops_counts, &self.global_ops_counts].into_iter().find_map(|c| c.get(usize::from(ops_id)).copied().filter(|&n| n != 0));
                if avail != Some(ops_count) {
                    return Err(unsupported_feature_at("buffer_removal_timing_ops_unavailable", env.offset, "BRT operating point id/count does not match an available OPS", "6.11"));
                }
            }
            self.brt_count = match self.brt_count { BrtCount::None => BrtCount::One, BrtCount::One => BrtCount::Multiple(env.offset), m @ BrtCount::Multiple(_) => m };
            Ok(())
        };
        fn observe_metadata(&mut self, env: ObuEnvelope<'_>, expected_suffix: bool) -> Result<()> => {
            parse_metadata_obu(env, expected_suffix, |act| self.apply_metadata_action(&act))
        };
        pub(crate) fn apply_metadata_action(&mut self, act: &MetadataAction) -> core::result::Result<(), MetadataLimitExceeded> =>
            self.metadata.apply(act, Some(self.active_xlayer), self.tu_index);
        pub(super) fn replay_global_metadata(&mut self, global: &MetadataScopeStore) => { self.metadata = global.for_xlayer(self.active_xlayer, self.tu_index); };
        fn validate_frame_qm(&self, env: ObuEnvelope<'_>, core: &FrameHeaderCore, seq: &SequenceHeader) -> Result<()> => {
            let Some(setup) = core.setup_qm_params.filter(|s| s.using_qmatrix) else { return Ok(()) };
            let mut first = None;
            self.qm.check_frame_qm_refs(&setup, seq, env.header.embedded_layer_id, env.header.temporal_layer_id, false, |v| { if first.is_none() { first = Some(v); } });
            if let Some(v) = first {
                let (reason, msg) = match v {
                    FrameQmViolation::PlaneCountMismatch { .. } => ("quantizer_matrix_plane_count", "referenced QM plane count differs from the active sequence"),
                    FrameQmViolation::MlayerDependencyMissing { .. } => ("quantizer_matrix_mlayer_dependency", "referenced QM level violates MLayerDependencyMap"),
                    FrameQmViolation::TlayerDependencyMissing { .. } => ("quantizer_matrix_tlayer_dependency", "referenced QM level violates TLayerDependencyMap"),
                    FrameQmViolation::LevelUnavailable { .. } => return Ok(()),
                };
                return Err(unsupported_feature_at(reason, env.offset, msg, "6.17.6.2"));
            }
            Ok(())
        };
        fn active_user_qms(&self) -> Option<FrameUserQmLevels> => {
            let levels = std::array::from_fn(|i| self.qm.slots[i].as_ref().and_then(|s| s.payload.clone()));
            levels.iter().any(Option::is_some).then(|| Arc::new(levels))
        };
    }
}

def_fns! {
    pub(super) fn record_ops(counts: &mut [u8; 16], ops: &OperatingPointSet) => {
        if ops.reset_flag { *counts = [0; 16]; }
        if let Some(slot) = counts.get_mut(usize::from(ops.ops_id)) { *slot = ops.ops_cnt; }
    };
    fn build_user_qm_level(level: &QuantizerMatrixLevel) -> Option<FrameUserQmLevel> => {
        let matrices = level.matrices.as_ref()?;
        let mut transforms: [[Option<QmUserPlane>; 3]; 3] = std::array::from_fn(|_| std::array::from_fn(|_| None));
        for mat in matrices {
            let tx = match mat.transform { FundamentalQmTransform::Tx8x8 => 0, FundamentalQmTransform::Tx8x4 => 1, FundamentalQmTransform::Tx4x8 => 2 };
            for (plane, vals) in mat.planes.iter().enumerate() {
                if let Some(dst) = transforms[tx].get_mut(plane) {
                    *dst = Some(QmUserPlane { width: usize::from(vals.width), height: usize::from(vals.height), values: Arc::from(vals.values.clone()) });
                }
            }
        }
        Some(FrameUserQmLevel { transforms })
    };
    pub(crate) fn parse_validated_lcr(env: ObuEnvelope<'_>) -> Result<LayerConfigurationRecord> => {
        let rec = parse_obu_checked(env, |r| parse_layer_config_record(r, env.header.extended_layer_id), "layer_config_record_parse", "layer_config_record_tail", "decode requires a complete layer configuration record OBU", "5.8")?;
        let mut first = None;
        validate_lcr_record(&rec, |v| { if first.is_none() { first = Some(v); } });
        if let Some(v) = first {
            let issue = match v {
                LcrViolation::GlobalIdOutOfRange(id) => DecodeSourceIssue::sequence_header_conformance(env.offset, "6.8.2", format!("global LCR lcr_global_config_record_id {id} must be in 1..=7")),
                LcrViolation::GlobalXLayerMapInvalid(_) => DecodeSourceIssue::sequence_header_conformance(env.offset, "6.8.2", "global LCR lcr_xlayer_map must be in 1..=(1 << 31) - 1".to_owned()),
                LcrViolation::LocalIdZero => DecodeSourceIssue::obu_payload_parse(env.offset, "6.8.3", "lcr_local_id must be in 1..=7".to_owned()),
            };
            return Err(DecodeError::MalformedSource { issue });
        }
        Ok(rec)
    };
    pub(crate) fn parse_ops_obu(env: ObuEnvelope<'_>) -> Result<OperatingPointSet> =>
        parse_obu_checked(env, |r| parse_operating_point_set(r, env.header.extended_layer_id), "operating_point_set_parse", "operating_point_set_tail", "BRT resolution requires a complete operating point set OBU", "5.10");
    fn parse_obu_checked[T](env: ObuEnvelope<'_>, parse: impl FnOnce(&mut BitReader<'_>) -> splot_core::Result<T>, parse_reason: &'static str, tail_reason: &'static str, parse_msg: &'static str, spec: &'static str) -> Result<T> => {
        let mut reader = BitReader::new(env.payload, env.payload_offset());
        let parsed = parse(&mut reader).map_err(|_| unsupported_feature_at(parse_reason, env.offset, parse_msg, spec))?;
        finish(&mut reader, env, tail_reason, spec)?;
        Ok(parsed)
    };
    pub(crate) fn parse_metadata_obu(env: ObuEnvelope<'_>, expected_suffix: bool, mut on_action: impl FnMut(MetadataAction) -> core::result::Result<(), MetadataLimitExceeded>) -> Result<()> => {
        let mut reader = BitReader::new(env.payload, env.payload_offset());
        let mut on_action = |act| on_action(act).map_err(|MetadataLimitExceeded| unsupported_feature_at("metadata_frame_unit_limit", env.offset, "more metadata units apply to one frame than the decoder holds", "6.16.3"));
        let store = |layer_idc, persistence_idc, xlayer_map, maps: &[u8], unit| MetadataAction::Store {
            persistence: MetadataPersistence::from_idc(persistence_idc), layers: metadata_layers(&env.header, layer_idc, xlayer_map, maps), unit,
        };
        match env.header.obu_type {
            ObuType::MetadataShort => {
                let short = parse_metadata_short(&mut reader, env.payload.len()).map_err(|_| unsupported_feature_at("metadata_short_parse", env.offset, "decode requires a complete metadata short OBU", "5.17.2"))?;
                if short.metadata_is_suffix != expected_suffix { return Err(metadata_order_error(env, expected_suffix)); }
                finish(&mut reader, env, "metadata_short_tail", "5.17.2")?;
                if short.muh_cancel_flag { on_action(MetadataAction::Cancel(short.metadata_type))?; }
                else if let Some(unit) = short.unit {
                    on_action(store(short.muh_layer_idc, short.muh_persistence_idc, None, &[], unit))?;
                }
            }
            ObuType::MetadataGroup => {
                let group = parse_metadata_group(&mut reader, env.header.extended_layer_id).map_err(|_| unsupported_feature_at("metadata_group_parse", env.offset, "decode requires a complete metadata group OBU", "5.17.3"))?;
                if group.metadata_is_suffix != expected_suffix { return Err(metadata_order_error(env, expected_suffix)); }
                finish(&mut reader, env, "metadata_group_tail", "5.17.3")?;
                for gu in group.units {
                    if gu.muh_cancel_flag { on_action(MetadataAction::Cancel(gu.metadata_type))?; }
                    else if let (Some(layer_idc), Some(persistence_idc), Some(unit)) = (gu.muh_layer_idc, gu.muh_persistence_idc, gu.unit) {
                        on_action(store(layer_idc, persistence_idc, gu.muh_xlayer_map, &gu.muh_mlayer_maps, unit))?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    };
    fn finish(reader: &mut BitReader<'_>, env: ObuEnvelope<'_>, reason: &'static str, spec: &'static str) -> Result<()> =>
        finish_obu_payload(reader, env.payload, env.header.obu_type.is_extensible_obu())
            .map_err(|_| unsupported_feature_at(reason, env.offset, "output-effect OBU has a malformed payload tail", spec));
    fn malformed_obu_payload(env: ObuEnvelope<'_>, spec: &'static str, err: impl core::fmt::Display) -> DecodeError =>
        DecodeError::MalformedSource { issue: DecodeSourceIssue::obu_payload_parse(env.offset, spec, err.to_string()) };
    fn metadata_order_error(env: ObuEnvelope<'_>, expected_suffix: bool) -> DecodeError => unsupported_feature_at(
        "metadata_prefix_suffix_order", env.offset,
        if expected_suffix { "metadata following frame data must signal metadata_is_suffix equal to 1" } else { "metadata preceding frame data must signal metadata_is_suffix equal to 0" },
        "7.3.3",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::headers::metadata::{MetadataHdrCll, MetadataPayload, MetadataType};
    use splot_core::hls_state::ancillary::{
        METADATA_LAYER_CURRENT, METADATA_LAYER_GLOBAL, METADATA_LAYER_VALUES, QmSlotRecord,
    };
    use splot_core::obu::ObuHeader;
    use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
    use splot_core::types::TemporalLayerId;
    use splot_core::write::BitWriter;

    const OLK_FIXTURE: &[u8] =
        include_bytes!("../../../../tests/conformance/vectors/valid/syn-standalone-olk-64x64.ivf");

    macro_rules! t_items { ($($i:item)*) => { $($i)* }; }
    t_items! {
    fn brt_bytes(br_time: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bit(0).unwrap();
        w.write_rg(br_time, 4).unwrap();
        w.write_trailing_bits(8 - w.bit_len() % 8).unwrap();
        w.into_bytes()
    }
    fn brt_env(payload: &[u8], offset: u64) -> ObuEnvelope<'_> {
        ObuEnvelope {
            offset: ByteOffset::new(offset), size: (payload.len() + 1) as u32, payload,
            header: ObuHeader {
                has_header_extension: false, obu_type: ObuType::BufferRemovalTiming,
                temporal_layer_id: TemporalLayerId::BASE, embedded_layer_id: EmbeddedLayerId::BASE,
                extended_layer_id: ExtendedLayerId::BASE, header_size_bytes: 1,
            },
        }
    }
    fn olk_frame() -> (ObuEnvelope<'static>, SequenceHeader, FrameHeaderCore) {
        let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(OLK_FIXTURE) else { unreachable!() };
        let find = |t| *ivf.frames.iter().flat_map(|f| &f.obus).find(|o| o.header.obu_type == t).unwrap();
        let (se, fe) = (find(ObuType::SequenceHeader), find(ObuType::OpenLoopKey));
        let seq = crate::pipeline::parse_sequence(se).unwrap();
        let core = crate::pipeline::parse_frame_core(fe, &seq).unwrap();
        (fe, seq, core)
    }
    fn store_md(s: &mut OutputEffectState, ml: u8, idc: u8, pers: u8, map: Option<u8>, cll: u16) {
        let mut header = brt_env(&[], 0).header;
        header.embedded_layer_id = EmbeddedLayerId::from_bits(ml);
        s.apply_metadata_action(&MetadataAction::Store {
            persistence: MetadataPersistence::from_idc(pers), layers: metadata_layers(&header, idc, None, map.as_slice()),
            unit: MetadataUnit { metadata_type: MetadataType::HdrCll, payload_size: 4, payload: MetadataPayload::HdrCll(MetadataHdrCll { max_cll: cll, max_fall: 0 }) },
        }).unwrap();
    }

    #[test]
    fn brt_classification_duplicate_and_malformed_cases() {
        let (mut ops, brt) = (OutputEffectState::new(), brt_env(&[0b1001_1001, 0b0100_0000], 10));
        assert!(ops.observe_brt(brt).is_err());
        ops.global_ops_counts[3] = 1;
        ops.observe_brt(brt).unwrap();
        ops.local_ops_counts[3] = 2;
        assert!(ops.observe_brt(brt).is_err());
        (ops.local_ops_counts[3], ops.global_ops_counts[3]) = (1, 2);
        ops.observe_brt(brt).unwrap();

        let (env, seq, base) = olk_frame();
        let (first, second) = (brt_bytes(0), brt_bytes(1));
        for (imm, imp, two, exp) in [
            (true, false, true, BrtCount::Multiple(ByteOffset::new(20))),
            (false, true, true, BrtCount::Multiple(ByteOffset::new(20))),
            (false, false, false, BrtCount::One),
        ] {
            let mut s = OutputEffectState::new();
            s.observe_brt(brt_env(&first, 10)).unwrap();
            if two { s.observe_brt(brt_env(&second, 20)).unwrap(); }
            let mut c = base.clone();
            (c.immediate_output_frame, c.implicit_output_frame) = (Some(imm), Some(imp));
            s.prepare_frame(env, &c, &seq, false, Some(4)).unwrap();
            assert_eq!(s.brt_count, exp);
            let _ = s.finish_frame(EmbeddedLayerId::BASE);
            assert_eq!(s.brt_count, BrtCount::None);
        }
        let mut dup = OutputEffectState::new();
        for (b, o) in [(&first, 10), (&second, 20), (&first, 30)] { dup.observe_brt(brt_env(b, o)).unwrap(); }
        store_md(&mut dup, 0, METADATA_LAYER_CURRENT, 1, None, 10);
        let mut c = base.clone();
        (c.immediate_output_frame, c.implicit_output_frame) = (Some(false), Some(false));
        assert!(matches!(
            dup.prepare_frame(env, &c, &seq, true, Some(7)),
            Err(DecodeError::MalformedSource { issue }) if issue.spec_section() == Some("7.3.4") && issue.offset() == Some(ByteOffset::new(20)) && issue.frame_index() == Some(7)
        ));
        assert_eq!(dup.metadata.items().len(), 1);
        let mut missing = base;
        missing.implicit_output_frame = None;
        assert!(matches!(OutputEffectState::new().prepare_frame(env, &missing, &seq, false, Some(8)), Err(DecodeError::HeaderState { source: DecodeHeaderStateError::MissingFrameOutputClassification })));
        let mut bad_tail = first.clone();
        bad_tail.push(0x80);
        for (payload, off) in [(&first[..0], 30u64), (bad_tail.as_slice(), 40)] {
            let mut s = OutputEffectState::new();
            assert!(matches!(s.observe_brt(brt_env(payload, off)), Err(DecodeError::MalformedSource { issue }) if issue.spec_section() == Some("5.12") && issue.offset() == Some(ByteOffset::new(off))));
            assert_eq!(s.brt_count, BrtCount::None);
        }
    }

    #[test]
    fn metadata_persistence_cancel_scoping_and_cvs_pruning() {
        let clls = |units: &[MetadataUnit]| -> Vec<u16> {
            units.iter().filter_map(|u| match &u.payload { MetadataPayload::HdrCll(c) => Some(c.max_cll), _ => None }).collect()
        };
        let mut s = OutputEffectState::new();
        for (idc, p, v) in [(METADATA_LAYER_GLOBAL, 0, 10), (METADATA_LAYER_CURRENT, 1, 20), (METADATA_LAYER_GLOBAL, 0, 30)] { store_md(&mut s, 0, idc, p, None, v); }
        assert_eq!(s.metadata.items().len(), 2);
        s.apply_metadata_action(&MetadataAction::Cancel(MetadataType::HdrCll)).unwrap();
        assert!(s.metadata.items().len() == 1 && s.metadata.items()[0].persistence == MetadataPersistence::Global);

        let mut s = OutputEffectState::new();
        for (ml, p, v) in [(0, 1, 10), (0, 1, 20), (0, 3, 30), (1, 3, 50)] { store_md(&mut s, ml, METADATA_LAYER_CURRENT, p, None, v); }
        assert_eq!(s.metadata.items().len(), 2);
        s.apply_metadata_action(&MetadataAction::Cancel(MetadataType::HdrCll)).unwrap();
        assert!(s.metadata.items().is_empty());

        let mut s = OutputEffectState::new();
        for (ml, idc, p, map, v) in [
            (0, METADATA_LAYER_GLOBAL, 0, None, 10), (0, METADATA_LAYER_CURRENT, 1, None, 20),
            (1, METADATA_LAYER_CURRENT, 2, None, 30), (0, METADATA_LAYER_VALUES, 1, Some(0b01), 40), (1, METADATA_LAYER_VALUES, 2, Some(0b10), 50),
        ] { store_md(&mut s, ml, idc, p, map, v); }
        assert_eq!(clls(&s.finish_frame(EmbeddedLayerId::BASE).metadata), [10, 40]);
        assert_eq!(clls(&s.finish_frame(EmbeddedLayerId::from_bits(1)).metadata), [10, 30, 50]);
        assert_eq!(clls(&s.finish_frame(EmbeddedLayerId::from_bits(1)).metadata), [10]);

        let (env, seq, core) = olk_frame();
        let mut s = OutputEffectState::new();
        store_md(&mut s, 0, METADATA_LAYER_GLOBAL, 1, None, 10);
        s.begin_temporal_unit();
        store_md(&mut s, 0, METADATA_LAYER_CURRENT, 1, None, 20);
        s.prepare_frame(env, &core, &seq, true, None).unwrap();
        assert_eq!(s.metadata.items().len(), 1);
    }

    #[test]
    fn metadata_storage_is_bounded() {
        let observe = |units: Vec<Vec<u8>>| {
            let count = units.len() - 1;
            let mut payload = vec![0, 0x80 | (count & 0x7f) as u8, (count >> 7) as u8];
            payload.extend(units.concat());
            payload.push(0x80);
            let header = ObuHeader { obu_type: ObuType::MetadataGroup, ..brt_env(&[], 0).header };
            let mut s = OutputEffectState::new();
            let result = s.observe_metadata(ObuEnvelope { payload: &payload, header, ..brt_env(&[], 9) }, false);
            (result, s.metadata.items().len(), s.finish_frame(EmbeddedLayerId::BASE).metadata.len())
        };
        let icc = MetadataType::IccProfile.value() as u8;
        let unit = |ty: u8, layer_idc: u8, persistence: u8| vec![ty, 3 << 1, 0, layer_idc << 5 | persistence << 2, 0];
        let masked = |mask: u8| vec![icc, 4 << 1, 0, METADATA_LAYER_VALUES << 5 | 1 << 2, 0, mask];
        for (units, stored, shown) in [
            ((11..=127).map(|ty| unit(ty, METADATA_LAYER_GLOBAL, 1)).collect(), 0, 0),
            ((4..=7).map(|persistence| unit(icc, METADATA_LAYER_GLOBAL, persistence)).collect(), 0, 0),
            ((4..=7).map(|layer_idc| unit(icc, layer_idc, 2)).collect(), 0, 0),
            ((1..=u8::MAX).rev().map(masked).collect(), 8, 1),
            (vec![unit(icc, METADATA_LAYER_GLOBAL, 2); 1024], 1024, 1024),
        ] {
            let (result, kept, applied) = observe(units);
            assert!(result.is_ok() && (kept, applied) == (stored, shown), "{result:?} {kept} {applied}");
        }
        assert!(matches!(
            observe(vec![unit(icc, METADATA_LAYER_GLOBAL, 2); 1025]),
            (Err(DecodeError::UnsupportedFeature { unsupported }), 1024, _)
                if unsupported.reason() == "metadata_frame_unit_limit" && unsupported.byte_offset() == Some(ByteOffset::new(9))
        ));

        let mut s = OutputEffectState::new();
        store_md(&mut s, 7, METADATA_LAYER_CURRENT, 2, None, 10);
        s.begin_temporal_unit();
        assert!(s.metadata.items().is_empty());
        let mut global = MetadataScopeStore::default();
        for id in 1..=2000u32 {
            let header = ObuHeader { extended_layer_id: splot_core::types::GLOBAL_XLAYER_ID, ..brt_env(&[], 0).header };
            let layers = metadata_layers(&header, METADATA_LAYER_VALUES, Some(id), &[id as u8 | 1; 11]);
            let unit = MetadataUnit { metadata_type: MetadataType::HdrCll, payload_size: 4, payload: MetadataPayload::HdrCll(MetadataHdrCll { max_cll: 1, max_fall: 0 }) };
            global.apply(&MetadataAction::Store { persistence: MetadataPersistence::Basic, layers, unit }, None, 0).unwrap();
        }
        assert!(global.items().len() <= 11 * 8);
    }

    fn parse_seq_from(bytes: &[u8]) -> (Vec<splot_core::annexb::ObuEnvelope<'_>>, splot_core::headers::sequence::SequenceHeader) {
        let obus = splot_core::annexb::parse_annex_b_obus(bytes).unwrap();
        let o = obus.iter().find(|o| o.header.obu_type == ObuType::SequenceHeader).unwrap();
        let seq = splot_core::headers::sequence::parse_sequence_header(&mut BitReader::new(o.payload, o.payload_offset())).unwrap();
        (obus, seq)
    }

    #[test]
    fn ci_scoping_mfh_qm_dependencies_switch_reset_and_annex_a_lcr() {
        let ci = |scan: u8| parse_content_interpretation(&mut BitReader::new(&[scan << 6], ByteOffset::new(0))).unwrap();
        let (mut env, mut seq, mut core) = olk_frame();
        let (ci0, ci1, mut s) = (ci(0), ci(1), OutputEffectState::new());
        s.ci.active = [Some(ci0), Some(ci1), None, None, None, None, None, None];
        s.ci.in_current_tu[0] = Some(ci1);
        assert!(matches!(s.prepare_frame(env, &core, &seq, false, None), Err(DecodeError::UnsupportedFeature { unsupported }) if unsupported.reason() == "content_interpretation_changed_in_cvs"));
        s.ci.in_current_tu = [None, Some(ci1), None, None, None, None, None, None];
        let mut ml1_env = env;
        ml1_env.header.embedded_layer_id = EmbeddedLayerId::from_bits(1);
        s.prepare_frame(ml1_env, &core, &seq, false, None).unwrap();
        assert_eq!((s.finish_frame(EmbeddedLayerId::BASE).content_interpretation, s.finish_frame(EmbeddedLayerId::from_bits(1)).content_interpretation), (Some(ci0), Some(ci1)));

        let (_, sparse_seq) = parse_seq_from(include_bytes!("../../../../tests/conformance/vectors/valid/syn-tlayer4-sparse-dependencies.obu"));
        let mfh_id = MfhId::from_raw(1);
        s.mfh.insert(MultiFrameHeaderRecord {
            mfh_id, mfh_seq_header_id: sparse_seq.general.seq_header_id, mfh_tlayer_id: TemporalLayerId::from_bits(1),
            mfh_mlayer_id: EmbeddedLayerId::BASE, mfh_frame_size: None, mfh_seg_info_present_flag: false,
            mfh_ext_seg_flag: None, mfh_allow_seg_info_change: None, mfh_segment_info: None,
            mfh_deblocking_filter_update: false, mfh_apply_deblocking_filter: [false; 4], offset: ByteOffset::new(0),
        });
        env.header.temporal_layer_id = TemporalLayerId::from_bits(1);
        assert!(s.resolve_mfh_record(env, &sparse_seq, mfh_id).is_ok());
        env.header.temporal_layer_id = TemporalLayerId::from_bits(2);
        assert!(matches!(s.resolve_mfh_record(env, &sparse_seq, mfh_id), Err(DecodeError::UnsupportedFeature { unsupported }) if unsupported.reason() == "multi_frame_header_layer_dependency"));

        let mk_slot = |m, t| Some(QmSlotRecord { mlayer_id: Some(m), tlayer_id: Some(t), data_present: false, num_planes: 3, payload: None });
        s.qm.slots[2] = mk_slot(0, 1);
        let setup = core.setup_qm_params.as_mut().unwrap();
        (setup.using_qmatrix, setup.pic_qm_num_minus_1) = (true, 0);
        (setup.levels[0].qm_y, setup.levels[0].qm_u, setup.levels[0].qm_v) = (2, 2, 2);
        env.header.temporal_layer_id = TemporalLayerId::from_bits(1);
        assert!(s.validate_frame_qm(env, &core, &sparse_seq).is_ok());
        env.header.temporal_layer_id = TemporalLayerId::from_bits(2);
        assert!(matches!(s.validate_frame_qm(env, &core, &sparse_seq), Err(DecodeError::UnsupportedFeature { unsupported }) if unsupported.reason() == "quantizer_matrix_tlayer_dependency"));

        let ml1 = EmbeddedLayerId::from_bits(1);
        seq.general.max_mlayer_id = ml1;
        seq.general.mlayer_dependency_map = splot_core::headers::sequence::MLayerDependencyMap::default_for(ml1);
        let pres = seq.general.mlayer_dependency_map.presence_map();
        s.qm.qm_protected = 0;
        for (layer, expect) in [(ml1, (true, false)), (EmbeddedLayerId::BASE, (false, false))] {
            (s.qm.slots[0], s.qm.slots[1]) = (mk_slot(0, 0), mk_slot(1, 0));
            s.qm.reset_for_switch_or_ras(layer, Some(&pres));
            assert_eq!((s.qm.slots[0].is_some(), s.qm.slots[1].is_some()), expect);
        }

        let (obus, mut ml_seq) = parse_seq_from(include_bytes!("../../../../tests/conformance/vectors/valid/syn-mlayer2-crossref-8bit.obu"));
        let lcr_obu = *obus.iter().find(|o| o.header.obu_type == ObuType::LayerConfigurationRecord).unwrap();
        let frame_obu = *obus.iter().find(|o| o.header.obu_type == ObuType::ClosedLoopKey).unwrap();
        let mut s = OutputEffectState::new();
        ml_seq.general.seq_profile_idc = splot_core::headers::sequence::ProfileIdc::from_bits(1);
        assert!(s.validate_annex_a_lcr(frame_obu, &ml_seq).is_err());
        ml_seq.general.seq_profile_idc = splot_core::headers::sequence::ProfileIdc::from_bits(2);
        ml_seq.general.seq_lcr_id = splot_core::headers::sequence::LcrId::from_bits(1);
        for (mask, ok) in [(0b10, false), (0b01, true), (0b10, false)] {
            s.apply_global_lcr(1, mask);
            assert_eq!(s.validate_annex_a_lcr(frame_obu, &ml_seq).is_ok(), ok);
        }
        s.observe_prefix_obu(lcr_obu, &ml_seq).unwrap();
        ml_seq.general.seq_profile_idc = splot_core::headers::sequence::ProfileIdc::from_bits(1);
        assert!(s.validate_annex_a_lcr(frame_obu, &ml_seq).is_ok());
    }
    }
}
