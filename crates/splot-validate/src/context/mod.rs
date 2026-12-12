// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stateful validator context for checks that depend on earlier OBUs.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::error::{Error, TileParamsErrorKind};
use splot_core::headers::content_interpretation::ContentInterpretation;
use splot_core::headers::film_grain::{FilmGrainObu, FilmGrainScalingPoint, MAX_FILM_GRAIN};
use splot_core::headers::frame::{
    CCSO_BAND_NUM, CcsoParams, FrameHeaderCore, FrameHeaderParseStatus, FrameHeaderPrefix,
    FrameType, RefSlotFacts, RefSlotState, ReferenceHeaderState, SetupQmParams, TileInfo,
    TipFrameMode, init_core_from_prefix, is_key_or_switch, parse_core_body_in_layers,
    parse_frame_header_prefix,
};
use splot_core::headers::layer_config_record::{
    LayerConfigurationRecord, LcrGlobalInfo, LcrRepInfo,
};
use splot_core::headers::metadata::{
    MetadataPayload, MetadataScanType, MetadataTimecode, MetadataUnit,
};
use splot_core::headers::operating_point_set::{OperatingPointSet, OpsMlayerSource};
use splot_core::headers::quantizer_matrix::{NUM_CUSTOM_QMS, QuantizerMatrixObu};
use splot_core::headers::sequence::{
    MAX_NUM_MLAYERS, MAX_SEQ_NUM, MLayerPresenceMap, SequenceHeader, SequenceHeaderGeneral,
    SequenceHeaderId, Tier, TimingInfo,
};
use splot_core::headers::tile_group::{
    FrameHeaderCopyOutcome, RecordedFrameHeaderBits, TileFramingDefect, TileGroupLayout,
    TileGroupStructureOutcome, check_tile_group_framing, parse_frame_header_copy,
    parse_tile_group_prefix, parse_tile_group_structure,
};
use splot_core::hls::{MAX_MFH_NUM, MfhId, MultiFrameHeaderRecord, MultistreamDecoderOperation};
use splot_core::obu::ObuHeader;
use splot_core::span::{BitOffset, ByteOffset};
use splot_core::tile::{MAX_TILE_COLS, MAX_TILE_ROWS};
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};

use crate::celu::{CeluRole, CodedExtendedLayerTracker, FrameFacts, Leadingness};
use crate::checks::ParsedObuPayload;
use crate::diagnostic::{Diagnostic, ValidationReport};
use crate::frame_unit::{FrameBoundary, FrameUnitSegmenter, SegRole, type_decided_output};
use crate::options::{ExternalHlsMode, ValidationOptions};
use crate::{MLayerSet, XLayerSet};
use splot_core::level::{
    InteroperabilityPoint, MIN_FRAME_DIMENSION, interoperability_point, is_reserved_level,
    level_limits,
};

mod ancillary;
mod frames;
pub(crate) mod layer_metadata;
mod layers;
mod reference_state;
mod sequence;
mod temporal_unit;
#[cfg(test)]
mod tests;

use self::ancillary::*;
use self::frames::*;
use self::layers::*;
use self::reference_state::*;
pub(crate) use self::sequence::parse_external_hls;
use self::sequence::*;
use self::temporal_unit::*;

pub(super) use splot_core::hls_state::payload_fingerprint;

type ReportedChecks = BTreeSet<(&'static str, u64, u64, u64, u64)>;
type ReportedDependencies = BTreeMap<u64, BTreeSet<(&'static str, u64, u64, u64)>>;
type LayerFrameHeaderCopyRecords = [[Option<FrameHeaderCopyRecord>; 4]; 8];

#[derive(Debug, Default)]
pub(crate) struct ValidatorContext {
    active_sequence_by_xlayer: [Option<SequenceHeaderId>; 32],
    sequence_fingerprints: BTreeMap<(ExtendedLayerId, SequenceHeaderId), (u64, u64)>,
    content_interpretations: BTreeMap<ContentInterpretationKey, ContentInterpretationRecord>,
    hls: HlsAvailabilityStore,
    ops: OpsAvailabilityStore,
    hdr_baselines: Vec<HdrBaselineRecord>,
    ci_rap_started_in_tu: [Option<u64>; 32],
    repaired_post_rap_in_tu: [Option<u64>; 32],
    scan_type: ScanTypeCvsState,
    timecode: TimecodeCvsState,
    temporal_unit: TemporalUnitState,
    cvs: CvsTracker,
    frames_seen_in_tu: XLayerSet,
    emitted_once: ReportedChecks,
    dep_emitted: ReportedDependencies,
    frame_confirmed_xlayers: XLayerSet,
    lcr_associations: BTreeMap<(ExtendedLayerId, SequenceHeaderId), LcrAssociation>,
    global_lcr_group_start: Option<u64>,
    active_global_lcr_references: [Option<ActiveGlobalLcrReference>; 32],
    global_lcr_keys_in_tu: u32,
    global_lcr_group_mismatches: u32,
    msdo: MsdoObserver,
    cmvs: CmvsTracker,
    distinct_mlayer: DistinctMlayerTracker,
    frame_confirmed_activation_cvs: [Option<u64>; 32],
    frame_confirmed_activation_tu: [Option<u64>; 32],
    frame_confirmed_activated_limits: [Option<(TemporalLayerId, EmbeddedLayerId)>; 32],
    ops_buffer_delay_sums: BTreeMap<OpsBufferDelayKey, BufferDelayBaseline>,
    seq_buffer_delay_sums: [Option<SeqBufferDelayBaseline>; 32],
    msdo_substream_max: Option<MsdoSubstreamMax>,
    frame_allocations: FrameAllocations,
    msdo_agreement_snapshots: Vec<MsdoWindowSnapshot>,
    msdo_identity: MsdoIdentityTracker,
    global_lcr_records: [Option<GlobalLcrRecord>; 8],
    annex_a_iop: AnnexAIopTracker,
    rap_replay: RapReplayTracker,
    frame_unit: FrameUnitSegmenter,
    frame_header_copy_record: [Option<Box<LayerFrameHeaderCopyRecords>>; 32],
    frame_header_copy_xlayers: XLayerSet,
    celu: CodedExtendedLayerTracker,
    embedded_layer_first_picture_seen: [[Option<u64>; 8]; 32],
    ci_first_celu: [Option<CiFirstCeluState>; 32],
    ci_observed_in_tu: [[Option<ByteOffset>; 8]; 32],
    ci_observed_xlayers: XLayerSet,
    reference_state: ReferenceStateTracker,
    pending_ref_update: Option<(ObuHeader, bool, FrameRefUpdate)>,
}

impl ValidatorContext {
    pub(crate) fn observe_obu(
        &mut self,
        obu: &ObuEnvelope<'_>,
        parsed: &mut ParsedObuPayload,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let first_picture_in_tu = self.first_picture_in_tu(obu.header.extended_layer_id);
        self.observe_cvs_boundary_events(obu, options, report);
        self.temporal_unit.observe_obu(obu, report);
        if obu.header.obu_type == ObuType::TemporalDelimiter {
            for state in self.hls.layers.iter_mut().flatten() {
                state.qm.clear_protected();
            }
        }
        self.annex_a_iop.note_xlayer(obu.header.extended_layer_id);
        if matches!(
            obu.header.obu_type,
            ObuType::LeadingTileGroup | ObuType::LeadingSef | ObuType::LeadingTip
        ) {
            self.rap_replay
                .note_leading_frame(obu.header.extended_layer_id);
        }
        let observed_frame = if obu.header.obu_type == ObuType::SequenceHeader {
            if let ParsedObuPayload::SequenceHeader(Ok(seq)) = parsed
                && seq.tail.as_ref().is_none_or(Result::is_ok)
                && let Some(sequence) = seq.header.take()
            {
                self.observe_sequence_header(obu, *sequence, options, report);
            }
            ObservedFrame::default()
        } else {
            let observed =
                self.observe_frame_bearing_obu(obu, first_picture_in_tu, options, report);
            self.validate_active_sequence_limits(obu, options, report);
            observed
        };
        self.count_distinct_mlayer(obu, options, report);
        match parsed {
            ParsedObuPayload::ContentInterpretation(Ok((ci, _))) => {
                self.observe_content_interpretation(obu, *ci, report);
            }
            ParsedObuPayload::MultiFrameHeader(Ok((mfh, tail))) => {
                self.observe_multi_frame_header(obu, mfh, tail.is_ok(), options, report);
            }
            ParsedObuPayload::LayerConfigurationRecord(Ok((record, Ok(())))) => {
                self.observe_layer_config_record(obu, record, options, report);
            }
            ParsedObuPayload::AtlasSegment(Ok((atlas, Ok(())))) => {
                self.observe_atlas_segment(obu, atlas.atlas_segment_id);
            }
            ParsedObuPayload::OperatingPointSet(Ok((ops, Ok(())))) => {
                self.observe_operating_point_set(obu, ops, options, report);
            }
            ParsedObuPayload::BufferRemovalTiming(Ok((brt, Ok(())))) => {
                self.observe_buffer_removal_timing(obu, brt, options, report);
            }
            ParsedObuPayload::QuantizationMatrix(Ok((qm, Ok(())))) => {
                self.observe_quantizer_matrix(obu, qm, report);
            }
            ParsedObuPayload::FilmGrain(Ok((fg, Ok(())))) => {
                self.observe_film_grain(obu, fg, report);
            }
            ParsedObuPayload::MetadataShort(Ok((short, _))) => {
                self.observe_metadata_short(obu, short, report);
            }
            ParsedObuPayload::MetadataGroup(Ok((group, _))) => {
                self.observe_metadata_group(obu, group, report);
            }
            ParsedObuPayload::Msdo(result) => {
                let valid_msdo = match result {
                    Ok((msdo, Ok(()))) => Some(*msdo),
                    _ => None,
                };
                self.observe_msdo(obu, valid_msdo, options, report);
            }
            _ => {}
        }
        let frame_bearing = is_frame_bearing(obu.header.obu_type);
        if frame_bearing {
            self.reset_coded_frame_window(obu.header.extended_layer_id);
        }
        let role = self.seg_role_for(obu, &observed_frame);
        let boundary = self.frame_unit.observe(obu, role, report);
        self.observe_frame_header_copy(obu, observed_frame.core.as_ref(), boundary, report);
        let celu_role = if frame_bearing {
            let (facts, bits) = self.frame_celu_facts(obu, observed_frame.core.as_ref(), boundary);
            if !obu.header.extended_layer_id.is_global() {
                match facts.boundary {
                    FrameBoundary::OpensNewUnit => self.celu.note_order_hint_bits(bits, obu.offset),
                    FrameBoundary::ContinuesUnit => {}
                    FrameBoundary::Ambiguous => self.celu.note_order_hint_bits(None, obu.offset),
                }
            }
            CeluRole::Frame(facts)
        } else {
            Self::celu_role_for(obu)
        };
        self.celu.observe(obu, celu_role, report);
        if frame_bearing {
            self.observe_reference_state(
                obu,
                first_picture_in_tu,
                observed_frame.core.as_ref(),
                boundary,
                report,
            );
            if !obu.header.extended_layer_id.is_global() {
                self.embedded_layer_first_picture_seen
                    [usize::from(obu.header.extended_layer_id.get())]
                    [usize::from(obu.header.embedded_layer_id.get())]
                .get_or_insert(self.cvs.tu_index);
            }
        }
    }
    pub(crate) fn finish(&mut self, options: &ValidationOptions, report: &mut ValidationReport) {
        self.temporal_unit.finish(report);
        self.cvs.flush_completed_tu(report);
        let cmvs_window_before_completion = self.cmvs.current_cmvs_start_tu_index();
        self.cmvs
            .complete_temporal_unit(self.cvs.tu_index, |d| report.push(d));
        self.resolve_deferred_doh_constraint(options, report);
        self.resolve_deferred_lcr_msdo_agreement(options, report);
        self.resolve_deferred_cmvs_boundary(options, report);
        self.resolve_global_lcr_group_agreement(self.cvs.tu_index, options, report);
        self.commit_annex_a_iop_pending(self.cvs.tu_index, options, report);
        self.flush_annex_a_iop_window(options, report);
        self.complete_msdo_temporal_unit(report);
        self.rap_replay
            .complete_temporal_unit(self.cvs.tu_index, options, report);
        for x in 0u8..32 {
            if self.scan_type.scopes[usize::from(x)].is_some() {
                self.flush_scan_type_scope(ExtendedLayerId::from_bits(x), u64::MAX, report);
            }
        }
        self.drop_pending_timecode_inference();
        self.frame_unit.finish(report);
        self.celu.set_doh_flag_active(
            self.doh_constraint_flag_active_for_completed_tu(cmvs_window_before_completion),
        );
        self.celu.finish(report);
        self.resolve_ci_first_celu_for_tu(self.cvs.tu_index, options, report);
        self.commit_pending_ref_update();
    }
    pub(crate) fn first_picture_in_tu(&self, xlayer: ExtendedLayerId) -> bool {
        !self.frames_seen_in_tu.contains(xlayer)
    }
}
