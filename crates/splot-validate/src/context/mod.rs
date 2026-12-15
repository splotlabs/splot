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
            FrameType, RefSlotFacts, RefSlotState, ReferenceHeaderState, SetupQmParams, TileInfo,
            TipFrameMode, init_core_from_prefix, is_key_or_switch, parse_core_body_in_layers,
            parse_frame_header_prefix,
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
            parse_tile_group_prefix, parse_tile_group_structure,
        },
    },
    hls::{MAX_MFH_NUM, MfhId, MultiFrameHeaderRecord, MultistreamDecoderOperation},
    level::{
        InteroperabilityPoint, MIN_FRAME_DIMENSION, interoperability_point, is_reserved_level,
        level_limits,
    },
    obu::ObuHeader,
    span::{BitOffset, ByteOffset},
    tile::{MAX_TILE_COLS, MAX_TILE_ROWS},
    types::{EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId},
};

use crate::celu::{CeluRole, CodedExtendedLayerTracker, FrameFacts};
use crate::checks::ParsedObuPayload;
use crate::diagnostic::{
    Diagnostic, ValidationReport, check_bit, check_err, check_warn, diag_err, emit_bit, emit_err,
    emit_warn, match_err,
};
use crate::frame_unit::{FrameBoundary, FrameUnitSegmenter, SegRole};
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
    active_seq: [Option<SeqId>; 32],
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
    frames_in_tu: XLayerSet,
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
    frame_unit: FrameUnitSegmenter,
    fh_copy: [Option<Box<LayerFhCopies>>; 32],
    fh_copy_x: XLayerSet,
    celu: CodedExtendedLayerTracker,
    emb_first_pic: [[Option<u64>; 8]; 32],
    ci_first_celu: [Option<(Option<u64>, MLayerSet, MLayerSet)>; 32],
    ci_in_tu: [[Option<Off>; 8]; 32],
    ci_in_tu_x: XLayerSet,
    refs: [Option<Box<ReferenceHeaderState>>; 32],
    pending_ref: Option<(ObuHeader, bool, FrameRefUpdate)>,
}

impl ValidatorContext {
    pub(crate) fn observe_obu(
        &mut self,
        obu: &Env<'_>,
        parsed: &mut ParsedObuPayload,
        opt: &Opt,
        rep: &mut Rep,
    ) -> Option<FrameHeaderCore> {
        use ParsedObuPayload as P;
        let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
        let first_pic = !self.frames_in_tu.contains(x);
        self.observe_cvs_boundary_events(obu, opt, rep);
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
        let fb = is_frame_bearing(ty);
        let first_tg = ty
            .is_tile_group()
            .then(|| obu.payload.first().map(|&b| b & 0x80 != 0))
            .flatten();
        let core = if ty == ObuType::SequenceHeader {
            if let ParsedObuPayload::SequenceHeader(Ok(seq)) = parsed
                && seq.tail.as_ref().is_none_or(Result::is_ok)
                && let Some(h) = seq.header.take()
            {
                self.observe_sequence_header(obu, *h, opt, rep);
            }
            None
        } else {
            let obs = fb
                .then(|| self.observe_frame_bearing_obu(obu, first_pic, first_tg, opt, rep))
                .flatten();
            self.validate_active_sequence_limits(obu, opt, rep);
            obs
        };
        self.count_distinct_mlayer(obu, opt, rep);
        match parsed {
            P::ContentInterpretation(Ok((ci, _))) => self.observe_ci(obu, *ci, rep),
            P::MultiFrameHeader(Ok((mfh, tail))) => {
                self.observe_mfh(obu, mfh, tail.is_ok(), opt, rep);
            }
            P::LayerConfigurationRecord(Ok((r, Ok(())))) => self.observe_lcr(obu, r, opt, rep),
            P::AtlasSegment(Ok((a, Ok(())))) => self.observe_atlas(obu, a.atlas_segment_id),
            P::OperatingPointSet(Ok((ops, Ok(())))) => self.observe_ops(obu, ops, opt, rep),
            P::BufferRemovalTiming(Ok((brt, Ok(())))) => self.observe_brt(obu, brt, opt, rep),
            P::QuantizationMatrix(Ok((qm, Ok(())))) => self.observe_qm(obu, qm, rep),
            P::FilmGrain(Ok((fg, Ok(())))) => self.observe_fg(obu, fg, rep),
            P::MetadataShort(Ok((s, _))) => {
                if let Some(u) = &s.unit {
                    self.observe_meta_unit(obu, s.muh_layer_idc, None, &[], u, rep);
                }
            }
            P::MetadataGroup(Ok((g, _))) => {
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
            P::Msdo(res) => self.observe_msdo(
                obu,
                res.as_ref()
                    .ok()
                    .filter(|(_, t)| t.is_ok())
                    .map(|(m, _)| *m),
                opt,
                rep,
            ),
            _ => {}
        }
        if fb && let Some(st) = self.hls.layers[usize::from(x.get())].as_deref_mut() {
            st.qm.reset_coded_frame_window();
            st.fg_updated = 0;
        }
        let frame = core;
        let core = frame.as_ref();
        let role = self.seg_role_for(obu, first_tg, core);
        let boundary = self.frame_unit.observe(obu, role, rep);
        self.observe_frame_header_copy(obu, core, boundary, rep);
        let celu_role = if fb {
            let facts = self.frame_celu_facts(obu, core, role, boundary);
            if !x.is_global() && facts.boundary == FrameBoundary::OpensNewUnit {
                self.celu
                    .note_order_hint_bits(facts.order_hint_bits, obu.offset);
            }
            CeluRole::Frame(facts)
        } else {
            Self::celu_role_for(obu)
        };
        self.celu.observe(obu, celu_role, rep);
        if fb {
            self.observe_reference_state(obu, first_pic, core, boundary, rep);
            if !x.is_global() {
                self.emb_first_pic[usize::from(x.get())]
                    [usize::from(obu.header.embedded_layer_id.get())]
                .get_or_insert(self.cvs.tu_index);
            }
        }
        frame
    }

    pub(crate) fn finish(&mut self, opt: &Opt, rep: &mut Rep) {
        self.complete_tu(true, opt, rep);
    }
    #[cfg(test)]
    pub(crate) fn first_picture_in_tu(&self, x: XId) -> bool {
        !self.frames_in_tu.contains(x)
    }
}
