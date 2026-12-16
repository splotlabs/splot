// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stateful validator context for checks that depend on earlier OBUs.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use splot_core::{
    annexb::ObuEnvelope,
    bitio::BitReader,
    error::{Error, TileParamsErrorKind},
    headers::{
        content_interpretation::ContentInterpretation,
        film_grain::{FilmGrainObu, FilmGrainScalingPoint, MAX_FILM_GRAIN},
        frame::{
            CCSO_BAND_NUM, CcsoParams, FrameHeaderCore, FrameHeaderParseStatus, FrameHeaderPrefix,
            FrameType, RefSlotState, SetupQmParams, TileInfo, TipFrameMode,
        },
        layer_config_record::{LayerConfigurationRecord, LcrGlobalInfo, LcrRepInfo},
        metadata::{MetadataPayload, MetadataScanType, MetadataTimecode, MetadataUnit},
        operating_point_set::{OperatingPointSet, OpsMlayerSource},
        quantizer_matrix::{NUM_CUSTOM_QMS, QuantizerMatrixObu},
        sequence::{
            MAX_NUM_MLAYERS, MAX_SEQ_NUM, MLayerPresenceMap, SequenceHeader, SequenceHeaderGeneral,
            SequenceHeaderId, Tier, TimingInfo,
        },
        tile_group::{
            FrameHeaderCopyOutcome, RecordedFrameHeaderBits, TileFramingDefect, TileGroupLayout,
            TileGroupStructureOutcome, check_tile_group_framing, parse_frame_header_copy,
            parse_tile_group_structure,
        },
    },
    hls::{MAX_MFH_NUM, MultiFrameHeader, MultiFrameHeaderRecord, MultistreamDecoderOperation},
    level::{
        InteroperabilityPoint, MIN_FRAME_DIMENSION, interoperability_point, is_reserved_level,
        level_limits,
    },
    obu::{FramePayloadPrefix, ObuPayload, ParsedObu, PayloadStatus},
    span::{BitOffset, ByteOffset},
    tile::{MAX_TILE_COLS, MAX_TILE_ROWS},
    types::{EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId},
};

use splot_parser::{
    FrameBoundary, FrameFacts, ObuFacts, Parser, SequenceReference, StoredSequenceHeader,
    StructureFact, StructureKind,
};

use crate::celu::{CeluFrame, CeluRole, CodedExtendedLayerTracker};
use crate::diagnostic::{
    Diagnostic, ValidationReport, check_bit, check_err, check_warn, diag_err, emit_bit, emit_err,
    emit_warn, match_err,
};
use crate::options::{ExternalHlsMode, ValidationOptions};
use crate::{MLayerSet, XLayerSet};

mod ancillary;
mod frames;
pub(crate) mod layer_metadata;
mod layers;
mod reference_state;
mod sequence;
mod temporal_unit;
#[cfg(test)]
mod tests;

pub(crate) use self::sequence::parse_external_hls;
use self::{ancillary::*, frames::*, layers::*, reference_state::*, sequence::*, temporal_unit::*};
pub(super) use splot_core::hls_state::payload_fingerprint;

macro_rules! opt_or {
    ($e:expr => $ret:expr) => {{
        let Some(v) = $e else { return $ret };
        v
    }};
    ($e:expr) => {{
        let Some(v) = $e else { return };
        v
    }};
}
macro_rules! defer_err {
    ($cvs:expr, $x:expr, $tu:expr, $rep:expr, $off:expr, $id:expr, $sec:expr; $($fmt:tt)+) => {
        $cvs.defer_or_emit($x, $tu, diag_err!($off, $id, $sec; $($fmt)+), $rep)
    };
}
pub(super) use {defer_err, opt_or};

type Env<'a> = ObuEnvelope<'a>;
type Opt = ValidationOptions;
type Rep = ValidationReport;
type XId = ExtendedLayerId;
type MId = EmbeddedLayerId;
type TId = TemporalLayerId;
type SeqId = SequenceHeaderId;
type Off = ByteOffset;
type ReportedChecks = BTreeSet<(&'static str, u64, u64, u64, u64)>;
type ReportedDeps = BTreeMap<u64, BTreeSet<(&'static str, u64, u64, u64)>>;
type LayerFhCopies = [[Option<FhCopyRec>; 4]; 8];
type TcInference = ([bool; 3], u64, XId, Option<HdrAssociation>);
type TcObsEntry = (u16, Off, u64, XId, Option<HdrAssociation>, [u8; 32]);
type GlcrRefEntry = (u64, Option<u8>, Option<Off>);
type OpsDelayEntry = (u64, (u64, u64, u64), u64);

#[derive(Debug, Default)]
pub(crate) struct ValidatorContext {
    parser: Parser,
    seq_fps: BTreeMap<(XId, SeqId), (u64, u64)>,
    cis: BTreeMap<(XId, MId), CiRec>,
    hls: HlsAvailabilityStore,
    ops: OpsAvailabilityStore,
    hdr_base: Vec<HdrRec>,
    ci_rap_tu: [Option<u64>; 32],
    repaired_rap_tu: [Option<u64>; 32],
    scan_scopes: [Vec<ScanObs>; 32],
    tc_inf: BTreeMap<(XId, MId), TcInference>,
    tc_obs: Vec<TcObsEntry>,
    tc_pend: Vec<(XId, Option<HdrAssociation>, Diagnostic)>,
    tu: TemporalUnitState,
    cvs: CvsTracker,
    once: ReportedChecks,
    dep_once: ReportedDeps,
    confirmed_x: XLayerSet,
    lcr_assoc: BTreeMap<(XId, SeqId), LcrAssoc>,
    glcr_group_start: Option<u64>,
    active_glcr_ref: [Option<GlcrRefEntry>; 32],
    glcr_keys_in_tu: u32,
    glcr_mismatches: u32,
    msdo: MsdoObserver,
    cmvs: CmvsTracker,
    dist_m: DistinctMlayerTracker,
    confirmed_cvs: [Option<u64>; 32],
    confirmed_tu: [Option<u64>; 32],
    confirmed_limits: [Option<(TId, MId)>; 32],
    ops_delay: BTreeMap<(XId, u8, u8), OpsDelayEntry>,
    seq_delay: [Option<(u64, u64, SeqId)>; 32],
    msdo_max: Option<([Option<SubStreamCeiling>; 32], bool, Off)>,
    allocs: FrameAllocations,
    msdo_snaps: Vec<(MultistreamDecoderOperation, Off, u64)>,
    msdo_prev_fp: Option<u64>,
    msdo_tu_fps: Vec<(u64, Off)>,
    msdo_tu_rap: bool,
    glcr_recs: [Option<GlobalLcrRec>; 8],
    iop: AnnexAIopTracker,
    rap: RapReplayTracker,
    fh_copy: [Option<Box<LayerFhCopies>>; 32],
    fh_copy_x: XLayerSet,
    celu: CodedExtendedLayerTracker,
    emb_first_pic: [[Option<u64>; 8]; 32],
    ci_first_celu: [Option<(Option<u64>, MLayerSet, MLayerSet)>; 32],
    ci_in_tu: [[Option<Off>; 8]; 32],
    ci_in_tu_x: XLayerSet,
}

impl ValidatorContext {
    pub(crate) fn observe_obu<'a>(
        &mut self,
        obu: &Env<'a>,
        opt: &Opt,
        rep: &mut Rep,
    ) -> ObuFacts<'a> {
        use ParsedObu as S;
        let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
        let facts = self.parser.observe(obu);
        self.observe_cvs_boundary_events(obu, &facts.structure, opt, rep);
        self.tu.observe_obu(obu, rep);
        if ty == ObuType::TemporalDelimiter {
            self.hls
                .layers
                .iter_mut()
                .flatten()
                .for_each(|st| st.qm.clear_protected());
        }
        if !x.is_global() {
            self.iop.pending.distinct_x.insert(x);
        }
        if ty.is_leading_frame() {
            self.rap.cur_leading.insert(x);
        }
        let (syntax, tail_ok) = match &facts.payload {
            Ok(ObuPayload {
                syntax: PayloadStatus::Parsed(syntax),
                tail,
            }) => (Some(syntax), !matches!(tail, Some(Err(_)))),
            _ => (None, false),
        };
        if let Some(S::SequenceHeader(seq)) = syntax {
            if facts.sequence.is_some() {
                self.observe_sequence_header(obu, seq, facts.replaced.as_deref(), opt, rep);
            }
        } else if ty != ObuType::SequenceHeader {
            if let Some(frame) = &facts.frame {
                self.observe_frame_bearing_obu(obu, &facts, frame, opt, rep);
            }
            self.validate_active_sequence_limits(obu, opt, rep);
        }
        self.count_distinct_mlayer(obu, opt, rep);
        match syntax {
            Some(S::ContentInterpretation(ci)) => self.observe_ci(obu, *ci, rep),
            Some(S::MultiFrameHeader(mfh)) => {
                self.observe_mfh(obu, mfh, facts.sequence, tail_ok, opt, rep);
            }
            Some(S::LayerConfigurationRecord(r)) if tail_ok => self.observe_lcr(obu, r, opt, rep),
            Some(S::AtlasSegment(a)) if tail_ok => self.observe_atlas(obu, a.atlas_segment_id),
            Some(S::OperatingPointSet(ops)) if tail_ok => self.observe_ops(obu, ops, opt, rep),
            Some(S::BufferRemovalTiming(brt)) if tail_ok => self.observe_brt(obu, brt, opt, rep),
            Some(S::QuantizationMatrix(qm)) if tail_ok => self.observe_qm(obu, qm, rep),
            Some(S::FilmGrain(fg)) if tail_ok => self.observe_fg(obu, fg, rep),
            Some(S::MetadataShort(s)) => {
                if let Some(u) = &s.unit {
                    self.observe_meta_unit(obu, s.muh_layer_idc, None, &[], u, rep);
                }
            }
            Some(S::MetadataGroup(g)) => {
                for gu in &g.units {
                    if let (Some(lid), Some(u)) = (gu.muh_layer_idc, &gu.unit) {
                        self.observe_meta_unit(
                            obu,
                            lid,
                            gu.muh_xlayer_map,
                            &gu.muh_mlayer_maps,
                            u,
                            rep,
                        );
                    }
                }
            }
            Some(S::Msdo(msdo)) if tail_ok => self.observe_msdo(obu, Some(*msdo), opt, rep),
            _ if ty == ObuType::Msdo => self.observe_msdo(obu, None, opt, rep),
            _ => {}
        }
        if facts.frame.is_some() {
            let st = self.hls.layer_mut(x);
            st.qm.reset_coded_frame_window();
            st.fg_updated = 0;
        }
        if ty != ObuType::TemporalDelimiter {
            report_structure(&facts.structure, false, rep);
        }
        let celu_role = if let Some(frame) = &facts.frame {
            self.observe_frame_header_copy(obu, frame, rep);
            let celu = self.frame_celu_facts(obu, frame);
            if !x.is_global() && celu.boundary == FrameBoundary::OpensNewUnit {
                self.celu
                    .note_order_hint_bits(celu.order_hint_bits, obu.offset);
            }
            CeluRole::Frame(celu)
        } else {
            Self::celu_role_for(obu)
        };
        self.celu.observe(obu, celu_role, rep);
        if let Some(frame) = &facts.frame {
            if frame.boundary == Some(FrameBoundary::OpensNewUnit) {
                self.ref_state_checks(obu, frame.core(), rep);
            }
            if !x.is_global() {
                self.emb_first_pic[usize::from(x.get())]
                    [usize::from(obu.header.embedded_layer_id.get())]
                .get_or_insert(self.cvs.tu_index);
            }
        }
        facts
    }

    pub(crate) fn finish(&mut self, opt: &Opt, rep: &mut Rep) {
        let structure = self.parser.end_temporal_unit();
        self.complete_tu(true, &structure, opt, rep);
    }
    pub(crate) fn active_sequence(&self, x: XId) -> Option<&SequenceHeader> {
        self.parser.active_sequence(x).map(|s| &s.header)
    }
}

/// Reports the departures from the coded frame unit structure (AV2 § 7.3.3 – § 7.3.5).
fn report_structure(facts: &[StructureFact], end_of_stream: bool, rep: &mut Rep) {
    use StructureKind as K;
    for &StructureFact { offset: off, kind } in facts {
        match kind {
            K::MissingCodedFrame if end_of_stream => {
                emit_warn!(rep, off, "frame-unit/missing-coded-frame", "7.3.3"; "a coded frame unit's head OBUs (content-interpretation / multi-frame-header / pre-frame) are not followed by a coded frame before the end of the bitstream; every coded frame unit must contain exactly one coded frame (the stream may be truncated)");
            }
            K::MissingCodedFrame => {
                emit_err!(rep, off, "frame-unit/missing-coded-frame", "7.3.3"; "a coded frame unit's head OBUs (content-interpretation / multi-frame-header / pre-frame) are not followed by a coded frame before the temporal unit ends; every coded frame unit must contain exactly one coded frame");
            }
            K::ContentInterpretationAfterFirstUnit => {
                emit_err!(rep, off, "frame-unit/ci-not-in-first-frame-unit", "7.3.8.10"; "OBU_CONTENT_INTERPRETATION appears outside the first coded frame unit of its embedded layer in the temporal unit");
            }
            K::RepeatedContentInterpretation => {
                emit_err!(rep, off, "frame-unit/duplicate-content-interpretation", "7.3.3"; "a coded frame unit carries more than one OBU_CONTENT_INTERPRETATION (zero or one permitted)");
            }
            K::LateContentInterpretation => {
                emit_err!(rep, off, "frame-unit/region-order", "7.3.3"; "OBU_CONTENT_INTERPRETATION must precede the multi-frame-header, pre-frame, and coded-frame regions of its coded frame unit");
            }
            K::LateMultiFrameHeader => {
                emit_err!(rep, off, "frame-unit/region-order", "7.3.3"; "OBU_MULTI_FRAME_HEADER must precede the pre-frame and coded-frame regions of its coded frame unit");
            }
            K::EarlySuffixMetadata => {
                emit_err!(rep, off, "frame-unit/suffix-metadata-before-coded-frame", "7.3.3"; "suffix metadata (metadata_is_suffix == 1) appears before the coded frame of its coded frame unit");
            }
            K::MissingFirstTileGroup => {
                emit_err!(rep, off, "frame-unit/first-tile-group-flag", "7.3.3"; "the first tile OBU of a coded frame must have is_first_tile_group == 1");
            }
            K::ExtraObuAfterShowExistingFrame => {
                emit_err!(rep, off, "frame-unit/sef-single-obu", "7.3.3"; "a SEF coded frame must consist of exactly one OBU; a non-SEF frame OBU follows the SEF in the same coded frame unit");
            }
            K::MixedFrameTypes { first, found } => {
                emit_err!(rep, off, "frame-unit/mixed-coded-frame-types", "7.3.3"; "the OBUs of a coded frame must all share one obu_type; {} follows {}", found.spec_name(), first.spec_name());
            }
            K::RepeatedBufferRemovalTiming => {
                emit_err!(rep, off, "frame-unit/buffer-removal-timing-multiplicity", "7.3.4"; "a coded non-output frame unit carries more than one OBU_BUFFER_REMOVAL_TIMING (zero or one permitted; an output frame unit permits more)");
            }
            _ => {}
        }
    }
}
