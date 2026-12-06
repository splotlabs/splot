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
    CCSO_BAND_NUM, CcsoParams, FrameHeaderCore, FrameHeaderParseInput, FrameHeaderParseStatus,
    FrameHeaderPrefix, FrameReferenceStateView, FrameType, InterControl, RESTRICTED_ORDER_HINT,
    SetupQmParams, TileInfo, TipFrameMode, parse_frame_header_core, parse_frame_header_prefix,
};
use splot_core::headers::layer_config_record::{
    LayerConfigurationRecord, LcrAggregateInfo, LcrFormatInfo, LcrRepInfo,
};
use splot_core::headers::metadata::{
    MetadataPayload, MetadataScanType, MetadataTimecode, MetadataUnit,
};
use splot_core::headers::operating_point_set::{OperatingPointSet, OpsMlayerInfo, OpsMlayerSource};
use splot_core::headers::quantizer_matrix::{NUM_CUSTOM_QMS, QuantizerMatrixObu};
use splot_core::headers::sequence::{
    CroppingWindow, MAX_NUM_MLAYERS, MAX_SEQ_NUM, MLayerDependencyMap, MLayerPresenceMap,
    SequenceHeader, SequenceHeaderGeneral, SequenceHeaderId, TLayerDependencyMap, Tier, TimingInfo,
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

use crate::annex_a::{
    InteroperabilityPoint, MIN_FRAME_DIMENSION, config_idc_allows_profile, interoperability_point,
    is_defined_config_idc, is_reserved_level, level_limits,
};
use crate::celu::{CeluRole, CodedExtendedLayerTracker, FrameFacts, Leadingness};
use crate::checks::ParsedObuPayload;
use crate::diagnostic::{Diagnostic, ValidationReport};
use crate::frame_unit::{FrameBoundary, FrameUnitSegmenter, SegRole, type_decided_output};
use crate::options::{ExternalHlsMode, ValidationOptions};
use crate::reference_state::{
    FrameRefUpdate, NUM_REF_FRAMES, ReferenceStateScratch, ReferenceStateTracker, SlotFacts,
    SlotState, is_key_or_switch, slot_facts,
};
use crate::{MLayerSet, XLayerSet};

mod annex_a_frame_limits;
mod annex_a_iop;
mod annex_a_value_space;
mod cmvs;
mod content_interpretation;
mod cvs;
mod external_hls;
pub(crate) use external_hls::parse_external_hls;
mod film_grain;
mod frame_facts;
mod frame_header_checks;
mod frame_header_copy;
mod frame_headers;
mod hls;
pub(crate) mod layer_metadata;
mod lcr;
mod lcr_agreement;
mod lcr_sequence_agreement;
mod metadata;
mod msdo;
mod ops;
mod ops_buffer_delay;
mod quantizer_matrix;
mod rap_replay;
mod reference_frames;
mod scan_type;
mod sequence;
mod temporal_unit;
#[cfg(test)]
mod tests;
mod tile_groups;
mod timecode;

use self::annex_a_frame_limits::FrameAllocations;
use self::annex_a_iop::*;
use self::annex_a_value_space::*;
use self::cmvs::*;
use self::content_interpretation::*;
use self::cvs::*;
use self::film_grain::*;
use self::frame_facts::*;
use self::frame_header_checks::*;
use self::frame_header_copy::*;
use self::frame_headers::*;
use self::hls::*;
use self::lcr::*;
use self::lcr_agreement::ActiveGlobalLcrReference;
use self::metadata::*;
use self::msdo::*;
use self::ops::*;
use self::ops_buffer_delay::*;
use self::quantizer_matrix::*;
use self::rap_replay::*;
use self::scan_type::*;
use self::sequence::*;
use self::temporal_unit::*;
use self::tile_groups::*;
use self::timecode::*;

/// Computes a stable 64-bit FNV-1a fingerprint over an OBU payload's bytes.
pub(super) fn payload_fingerprint(payload: &[u8]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET_BASIS;
    for &byte in payload {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

type LayerFrameHeaderCopyRecords = [[Option<FrameHeaderCopyRecord>; 4]; 8];

/// Stateful validator data derived from parseable high-level syntax OBUs.
#[derive(Debug, Default)]
pub(crate) struct ValidatorContext {
    active_sequence_by_xlayer: [Option<SequenceHeaderId>; 32],
    /// Payload fingerprints for activated sequence headers, keyed by
    /// `(obu_xlayer_id, seq_header_id)`, used to detect non-bit-identical repeats
    /// of an activated sequence header within a coded video sequence (AV2 § 7.3.6).
    /// Each value is `(fingerprint, tu_index)` where `tu_index` is the temporal unit
    /// of the header's latest appearance; the [`CvsTracker`] boundary events scope
    /// the map to the exact coded video sequence.
    sequence_fingerprints: BTreeMap<(ExtendedLayerId, SequenceHeaderId), (u64, u64)>,
    /// Content-interpretation records keyed by `(obu_xlayer_id, obu_mlayer_id)`
    /// within the coded video sequence of the extended layer (exact § 7.3.6
    /// boundaries via [`CvsTracker`]), used for cross-embedded-layer timing
    /// consistency (AV2 § 6.4.12) and repeated-CI identity (AV2 § 6.14).
    content_interpretations: BTreeMap<ContentInterpretationKey, ContentInterpretationRecord>,
    /// Availability of in-band HLS objects, for reference checks (AV2 § 7.3.8).
    hls: HlsAvailabilityStore,
    /// Active in-band operating point sets, with non-monotonic reset/update semantics
    /// (AV2 § 6.10.1, § 7.3.8.5). Kept separate from [`HlsAvailabilityStore`] because
    /// OPS state, unlike the other HLS records, is explicitly resettable.
    ops: OpsAvailabilityStore,
    /// HDR CLL / MDCV content baselines per coded-video-sequence scope, for the
    /// § 6.16.5 / § 6.16.6 "shall have the same content" checks: each record
    /// carries its unit's bitstream-derived embedded-layer association (see
    /// [`HdrAssociation`]) and a new unit is compared against every baseline of
    /// the same metadata type whose association intersects it. Independent of the
    /// § 6.16.3 cancellation semantics — the same-content rule carries no cancel
    /// exception, so a unit re-signaled after a cancel is still compared against
    /// the earlier content.
    hdr_baselines: Vec<HdrBaselineRecord>,
    /// For each extended layer, the temporal unit of its most recent random
    /// access point (AV2 § 7.3.8.11: the content interpretation parameters are
    /// initialized to defaults "at each random access point of the extended
    /// layer (i.e., at each temporal unit containing an OBU in the extended
    /// layer with obu_type equal to OBU_CLOSED_LOOP_KEY or OBU_OPEN_LOOP_KEY)").
    /// Scopes the § 6.16.10 Table 6.18 scan-type / CI pairings to the
    /// CI-parameter epoch; the CVS-scoped state (§ 6.14 repeated-CI identity,
    /// § 6.4.12 timing, § 7.3.6 stores) deliberately ignores it — an OLK does
    /// not start a new coded video sequence during sequential decoding
    /// (§ 7.4.4).
    ci_rap_started_in_tu: [Option<u64>; 32],
    /// The temporal unit in which [`ValidatorContext::repair_post_rap_ci_pairings`]
    /// last ran for each extended layer, so the § 7.3.8.11 RAP re-pair is idempotent
    /// within one temporal unit: a malformed temporal unit carrying two CLK/OLK random
    /// access points for the same extended layer would otherwise run the re-pair twice
    /// against the same post-epoch CI snapshot and duplicate every repaired diagnostic.
    /// The second CLK/OLK's `observe_ci_rap` keeps the epoch at this temporal unit and
    /// drops nothing new, so the guard short-circuits the redundant re-pair.
    repaired_post_rap_in_tu: [Option<u64>; 32],
    /// Scan-type metadata observations per coded-video-sequence scope, for the
    /// § 6.16.10 Table 6.18 consistency checks; see [`ScanTypeCvsState`]. Scoped to
    /// the coded video sequence via the [`CvsTracker`] CLK hook and flushed at the
    /// end of the bitstream (see [`ValidatorContext::finish`]).
    scan_type: ScanTypeCvsState,
    /// Timecode metadata state per coded-video-sequence scope, for the § 6.16.7
    /// inference-presence rules and the `ci_timing_info_present_flag`-gated n_frames
    /// bound; see [`TimecodeCvsState`]. Scoped to the coded video sequence via the
    /// [`CvsTracker`] CLK hook (the decoding-order inference chain resets at a CVS
    /// boundary).
    timecode: TimecodeCvsState,
    temporal_unit: TemporalUnitState,
    /// Exact coded-video-sequence boundary state (AV2 § 7.3.6); see [`CvsTracker`].
    cvs: CvsTracker,
    /// Extended layers that have produced a frame-bearing OBU since the most recent
    /// global temporal delimiter. Derives the per-extended-layer `FirstPictureInTU`
    /// — "the first frame unit in a coded extended layer unit in a temporal unit"
    /// (AV2 § 6.17.2) — for parsed frame headers (AV2 § 5.18.2 `startCVS`).
    frames_seen_in_tu: XLayerSet,
    /// Already-emitted § 6.10.7 / § 6.8.9 layer-dependency agreement findings, so
    /// the activation-driven re-checks never duplicate a diagnostic for the same
    /// pairing (a different activated sequence header gets a distinct key).
    emitted_dependency_findings: BTreeSet<DependencyFindingKey>,
    /// Already-emitted § 6.8.5 PTL-ceiling findings, so the activation-driven re-checks
    /// never duplicate a diagnostic. The key carries the LCR snapshot's content and the
    /// activated header's compared PTL values, so a non-identical LCR redefinition or a
    /// same-id sequence-header reconfiguration re-emits while an identical re-evaluation
    /// is idempotent (mirrors [`SubstreamMaxFindingKey`]).
    emitted_lcr_ptl_findings: BTreeSet<LcrPtlFindingKey>,
    /// Already-emitted § 6.8.8 rep-info mismatch findings; see
    /// [`Self::emitted_lcr_ptl_findings`] for the dedup discipline.
    emitted_lcr_rep_info_findings: BTreeSet<LcrRepInfoFindingKey>,
    /// Already-emitted § 6.8.9 `lcr_max_expected_width/height` sequence-max bound findings;
    /// see [`Self::emitted_lcr_ptl_findings`] for the dedup discipline.
    emitted_lcr_expected_dims_findings: BTreeSet<LcrExpectedDimsFindingKey>,
    /// Extended layers whose active sequence header was confirmed by a parsed
    /// frame-header reference (the § 5.18.2 `load_sequence_header` path), as
    /// opposed to the first-seen OBU-order fallback. The § 6.10.7 / § 6.8.9
    /// agreement checks treat a fallback activation as decidable only while it
    /// is the sole in-band candidate (see `agreement_activation_for`).
    frame_confirmed_xlayers: XLayerSet,
    /// § 6.4.1 LCR-association snapshots keyed by `(xlayer, seq_header_id)`:
    /// the header's `seq_lcr_id` resolved local-first-then-global against the
    /// LCRs present prior to the *latest observation* of that header, with the
    /// resolved record's embedded-layer maps as of that observation. § 6.4.1
    /// associates an LCR "present prior to this sequence header", so the
    /// § 6.8.9 agreement check must not re-resolve against the live store at a
    /// later activation (a post-header redefinition is not the associated
    /// record).
    lcr_associations: BTreeMap<(ExtendedLayerId, SequenceHeaderId), LcrAssociation>,
    global_lcr_group_start: Option<u64>,
    active_global_lcr_references: [Option<ActiveGlobalLcrReference>; 32],
    global_lcr_keys_in_tu: u32,
    global_lcr_group_mismatches: u32,
    /// Stateful § 5.6 MSDO observer (AV2 § 5.6 / § 7.3.2); see [`MsdoObserver`]. Feeds
    /// the [`CmvsTracker`] the § 7.3.2 condition-2 "differs from the previous OBU_MSDO"
    /// signal and holds no diagnostics of its own.
    msdo: MsdoObserver,
    /// Three-state § 7.3.2 coded-multistream-video-sequence begin/end tracker; see
    /// [`CmvsTracker`]. Scopes the § 6.4.1 cross-xlayer
    /// `monotonic_output_order_flag` check to a definitively-active CMVS. No
    /// `cmvs/*` diagnostics are emitted from the tracker itself.
    cmvs: CmvsTracker,
    /// Per-extended-layer distinct-`obu_mlayer_id` count within the current coded video
    /// sequence (AV2 § 6.4.1); see [`DistinctMlayerTracker`]. Reset at each § 7.3.6 CVS
    /// start and compared against the active sequence header's `SeqMaxMlayerCnt`.
    distinct_mlayer: DistinctMlayerTracker,
    /// For each extended layer with a frame-confirmed activation, the § 7.3.6 coded
    /// video sequence epoch ([`CvsTracker::cvs_epoch`]) in which that activation
    /// occurred. Used by `hls/multiple-active-sequence-headers` (AV2 § 7.3.6) to detect
    /// a second, different frame-confirmed activation within the *same* coded video
    /// sequence: a CLK that starts a new coded video sequence advances the epoch, so a
    /// re-activation across a CLK does not match. `None` is the implicit pre-first-CLK
    /// coded video sequence.
    frame_confirmed_activation_cvs: [Option<u64>; 32],
    /// For each extended layer, the [`CvsTracker::tu_index`] of its latest frame-confirmed
    /// sequence-header activation. Scopes the § 6.8.2 LCR DOH loop and the § 6.6 MSDO DOH
    /// loop to only the headers activated within the *current* CMVS window
    /// (`>= cmvs_start_tu_index`): both loops otherwise iterate the whole-history
    /// `frame_confirmed_xlayers` accumulator and would flag a non-monotonic header left
    /// active from an earlier, already-ended coded video sequence outside the current CMVS.
    frame_confirmed_activation_tu: [Option<u64>; 32],
    /// For each extended layer with a frame-confirmed activation, the
    /// `(max_tlayer_id, max_mlayer_id)` of the header *as activated* by the latest
    /// § 5.18.2 `load_sequence_header` (frame-confirmed) path — the in-force activated
    /// limits, snapshotted at activation rather than re-read from the live store.
    ///
    /// The § 6.2.2 `obu_tlayer_id`/`obu_mlayer_id <= max` constraints "apply after a
    /// sequence header OBU is activated" (§ 6.2.2 NOTE, mirror
    /// `06-syntax-structures-semantics.md` lines 197-198), so they are scoped to the
    /// *activated* header's window. A § 7.3.6 same-`seq_header_id` redefinition (legal only
    /// at a coded-video-sequence boundary) overwrites the live store the moment it is sent,
    /// but does not re-activate until its confirming frame; an OBU between the redefinition
    /// and that frame is still in the prior activation's window. Reading the live store there
    /// would compare against the not-yet-activated (e.g. tightened) limits — a false positive.
    /// `validate_active_sequence_limits` reads this snapshot for frame-confirmed layers so the
    /// limit follows the activation window, not the parse-order live store. A layer with only
    /// the first-seen OBU-order fallback (no frame confirmation) has no entry and falls back to
    /// the live store, preserving the eager pre-frame behavior.
    frame_confirmed_activated_limits: [Option<(TemporalLayerId, EmbeddedLayerId)>; 32],
    /// Last explicitly signalled `ops_decoder_buffer_delay + ops_encoder_buffer_delay`
    /// sum per `(obu_xlayer_id, ops_id, operating-point index)`, with the CVS epoch and
    /// § 6.10.1 reset generation in which it was observed, for the § 6.10.5
    /// buffer-delay sum-constancy checks. Annex E binds the delays per `(xId, opsID, op)`
    /// (`annex-e-decoder-model.md` lines 100–112), so the triple is the comparison key.
    /// Only explicitly signalled values enter this map; absent decoder-model info (and
    /// the Annex E resource-availability defaults) never write or clear an entry.
    ops_buffer_delay_sums: BTreeMap<OpsBufferDelayKey, BufferDelayBaseline>,
    /// Last explicitly signalled `decoder_buffer_delay + encoder_buffer_delay` sum of
    /// the frame-confirmed activated sequence header per extended layer, with the CVS
    /// epoch in which it was observed, for the § 6.4.13 cross-CVS advisory. Only
    /// frame-confirmed activations with explicit `seq_decoder_model_info()` populate
    /// this map; fallback-guess activations and headers without decoder-model info do
    /// not participate.
    seq_buffer_delay_sums: [Option<SeqBufferDelayBaseline>; 32],
    /// Already-emitted Annex A profile/level/tier value-space findings, keyed by
    /// `(xlayer, seq_header_id, cvs_generation_epoch, value_space_fingerprint)`, so the
    /// activation-driven re-checks emit each finding once per activated header per coded
    /// video sequence rather than per OBU (Annex A.2 Table A.1 / Annex A.4 Table A.7/A.9).
    /// The fingerprint ([`annex_a_value_space_fingerprint`]) covers the fields these checks
    /// inspect, so a § 7.3.6 same-`seq_header_id` redefinition that changes any checked
    /// field re-runs the checks instead of being suppressed by the prior activation's key.
    emitted_annex_a_value_space: BTreeSet<(
        ExtendedLayerId,
        SequenceHeaderId,
        u64,
        AnnexAValueSpaceFingerprint,
    )>,
    /// The most recently observed OBU_MSDO's `sub_xlayer_id[i] → (max_profile,
    /// max_level, max_tier)` mapping plus the MSDO's byte offset, recorded for the
    /// § 6.6 sub-stream PTL-ceiling agreement checks
    /// (`msdo/substream-profile-exceeds-max` / `-level-` / `-tier-`). `None` until the
    /// first parseable MSDO is seen. A later MSDO replaces it wholesale (§ 7.3.8.2
    /// requires a non-RAP MSDO to be identical to the previous one, so the live set is
    /// the active multistream operation). The recorded map is also the state the
    /// descoped Table A.4 IOP-presence machinery (`msdo-global-lcr-agreement`) will
    /// reuse.
    msdo_substream_max: Option<MsdoSubstreamMax>,
    frame_allocations: FrameAllocations,
    /// Every OBU_MSDO observed, accumulated for the § 6.8.2 MSDO↔global-LCR *agreement*
    /// (mirror lines 1646-1648: the constraints hold "when both an OBU_MSDO and an activated
    /// global LCR ... are present in the same coded multistream video sequence"). The live
    /// `msdo_substream_max` is last-wins (correct for the § 6.6 ceiling check — the live MSDO
    /// is the active operation), but the agreement must hold for every MSDO present in the
    /// CMVS: a per-MSDO last-wins overwrite would let an earlier non-conforming MSDO escape
    /// when a later conforming one replaced it before the deferred resolution. § 7.3.8.2's identity rule bounds this — a non-RAP MSDO must be identical
    /// to its predecessor, so distinct MSDOs only appear at RAPs — but distinct MSDOs CAN
    /// appear in one CMVS, so each is evaluated against the resolved LCR. Deduped by MSDO byte
    /// offset (one entry per OBU); the deferred resolution filters to the current CMVS window
    /// (`observed_tu_index >= cmvs_start`) and the `emitted_lcr_agreement` key (which carries
    /// the MSDO offset) keeps each per-MSDO disagreement to one emission.
    msdo_agreement_snapshots: Vec<MsdoWindowSnapshot>,
    /// Already-emitted § 6.6 sub-stream PTL-ceiling findings, keyed by
    /// `(xlayer, seq_header_id, cvs_generation_epoch, MSDO ceiling for the layer,
    /// activated-header value-space fingerprint)`, so the activation-driven and
    /// MSDO-arrival-driven re-checks emit each finding once per activated header per
    /// coded video sequence rather than per OBU. A § 7.3.6 same-`seq_header_id`
    /// redefinition that changes a checked PTL field, or a new MSDO that changes the
    /// ceiling, re-runs the checks (mirrors the `emitted_annex_a_value_space` dedup).
    emitted_substream_max: BTreeSet<SubstreamMaxFindingKey>,
    /// Already-emitted § 6.6 DOH-constraint findings (`msdo/doh-constraint-required`),
    /// keyed by `(xlayer, seq_header_id, cvs_generation_epoch)`, so the activation-
    /// driven and MSDO-arrival-driven re-checks emit once per activated header per coded
    /// video sequence rather than per OBU. The condition the rule checks
    /// (`monotonic_output_order_flag == 0` against `multistream_doh_constraint_flag ==
    /// 0`) is captured by the activated header id and CVS epoch — a redefinition keeping
    /// the same id and CVS but flipping the flag is a § 7.3.6 violation flagged
    /// elsewhere (`hls/repeated-sequence-header-not-identical`), so the triple key
    /// suffices.
    emitted_doh_constraint: BTreeSet<(ExtendedLayerId, SequenceHeaderId, u64)>,
    /// Per-temporal-unit § 7.3.8.2 MSDO-identity working state (current TU's RAP-ness
    /// and the fingerprint(s)+offset(s) of the MSDO(s) seen in this TU) plus the
    /// previous OBU_MSDO's payload fingerprint for the pairwise-previous identity
    /// comparison resolved at temporal-unit end. See [`MsdoIdentityTracker`].
    msdo_identity: MsdoIdentityTracker,
    /// In-band global layer configuration records by `lcr_global_config_record_id`, with
    /// the § 6.8.2 aggregate / per-substream PTL / DOH fields and the defining OBU offset
    /// (AV2 § 5.8.1). A redefinition of the same id overwrites the record. The
    /// [`HlsAvailabilityStore`] keeps only the `lcr_xlayer_map` for the § 7.3.8.3
    /// availability and § 6.4.1 association checks; this fuller record is what the § 6.8.2
    /// MSDO↔global-LCR agreement consumes once the chain has resolved an *activated*
    /// global LCR.
    global_lcr_records: [Option<GlobalLcrRecord>; 8],
    /// Already-emitted § 6.8.2 MSDO↔global-LCR agreement findings, keyed by the resolved
    /// `(global_config_record_id, MSDO/header byte offset, global-LCR byte offset, rule id,
    /// field discriminant)`, so the deferred CMVS-resolution evaluation does not re-emit the
    /// same disagreement on every subsequent temporal unit of the CMVS. The MSDO and
    /// global-LCR offsets change when either record is redefined, so a genuine new
    /// disagreement re-emits. The field discriminant distinguishes the several
    /// `lcr/msdo-aggregate-mismatch` sub-fields (config / interop / level / tier) and each
    /// disagreeing `sub_xlayer_id`, so two distinct disagreements of the same rule are not
    /// collapsed.
    emitted_lcr_agreement: BTreeSet<(u8, ByteOffset, ByteOffset, &'static str, u32)>,
    /// Already-emitted `cmvs/boundary-set-mismatch` findings, keyed by the MSDO offset of
    /// the disagreeing CMVS, so the deferred resolution emits the boundary-set
    /// disagreement once per CMVS rather than per temporal unit.
    emitted_cmvs_boundary: BTreeSet<ByteOffset>,
    /// The Annex A Table A.4 interoperability-point presence window over the current coded
    /// (multistream-)video-sequence; see [`AnnexAIopTracker`]. Evaluated at each coded
    /// video sequence boundary and at the end of the bitstream.
    annex_a_iop: AnnexAIopTracker,
    /// § 7.3.8.1 random-access-point HLS availability replay; see [`RapReplayTracker`].
    /// Records each HLS object's most recent in-band (re)send temporal unit and buffers
    /// references that resolved linearly so that, at temporal-unit completion (when the
    /// unit's § 7.4.1 random-access-point-ness and leading-frame-ness are known), a
    /// reference at/after a random access point whose object was not (re)sent in or after
    /// that point's temporal unit fires `hls/unavailable-at-random-access-point`
    /// (mirror `07-decoding-process.md` lines 685-693).
    rap_replay: RapReplayTracker,
    /// Coded-frame-unit segmentation and the § 7.3.3 / § 7.3.4 / § 7.3.5
    /// presence-order checks plus the § 7.3.8.10 first-coded-frame-unit CI rule;
    /// see [`FrameUnitSegmenter`]. Reset at each global temporal delimiter and
    /// flushed at the end of the bitstream.
    frame_unit: FrameUnitSegmenter,
    /// Per coded frame (keyed by the segmenter's `(xlayer, mlayer, tlayer)` triple), the
    /// recorded bits of the *first* tile group's completed frame header, used to check a
    /// non-first tile group's `frame_header_copy()` bit-for-bit (AV2 § 5.18.1 / § 6.17.1).
    ///
    /// Set when a first tile group's `frame_header_info()` parses to completion
    /// ([`FrameHeaderParseStatus::IntraHeaderComplete`]); the recorded `NumFrameHeaderBits`
    /// is the first header's exact bit length. The segmenter is the boundary authority: a
    /// tile group reported as [`FrameBoundary::OpensNewUnit`] resets the triple's record
    /// (a new coded frame), a [`FrameBoundary::ContinuesUnit`] non-first tile group pairs
    /// against it, and a [`FrameBoundary::Ambiguous`] boundary drops the pairing AND poisons
    /// (removes) the record — the unreadable delimiter may have opened a new coded frame, so
    /// the recorded header can no longer pair until the next [`FrameBoundary::OpensNewUnit`]
    /// re-records. Cleared at each global temporal delimiter (a coded frame does not span
    /// temporal units).
    frame_header_copy_record: [Option<Box<LayerFrameHeaderCopyRecords>>; 32],
    frame_header_copy_xlayers: XLayerSet,
    /// Coded-extended-layer-unit constraints (§ 7.3.6) and the § 7.3.7 / § 7.4.6 DOH
    /// OrderHint / OrderHintBits checks; see [`CodedExtendedLayerTracker`]. Sits above
    /// the frame-unit segmenter (keyed per `obu_xlayer_id` across a temporal unit). Reset
    /// at each global temporal delimiter (resolving the per-CELU and DOH constraints) and
    /// flushed at the end of the bitstream.
    celu: CodedExtendedLayerTracker,
    /// For each `(xlayer, mlayer)`, the **temporal-unit index** of that embedded
    /// layer's first observed coded picture — the § 6.16.5 / § 6.16.6 "first coded
    /// picture of that embedded layer in the coded video sequence" state. An HDR CLL
    /// / MDCV metadata unit associated with an embedded layer whose first coded
    /// picture has already passed (an entry exists and the layer is not currently in
    /// its first coded frame unit) violates the "shall be indicated at the first
    /// coded picture" sentence (mirror `06-syntax-structures-semantics.md` lines
    /// 3687-3688 / 3736-3737).
    ///
    /// The recorded TU index disambiguates CVS membership: an entry from an *earlier*
    /// temporal unit may belong to a different coded video sequence (a CLK later in
    /// the current temporal unit starts a new CVS for its extended layer, § 7.3.6), so
    /// a first-coded-picture finding against an earlier-TU entry is *deferred* to the
    /// temporal-unit flush via [`CvsTracker::defer_or_emit`] — exactly as the HDR
    /// repeat-content check defers an earlier-TU baseline. The CLK hook still prunes
    /// the entries for its extended layer at the boundary so a new CVS re-establishes
    /// its own first-picture state.
    embedded_layer_first_picture_seen: [[Option<u64>; 8]; 32],
    /// Per extended layer, the § 7.3.6 "content interpretation present in any CELU shall also
    /// be present in the first CELU of the sequence" PRESENCE state (mirror lines 560-562,
    /// `07-decoding-process.md#s-7-3-6`). For each extended layer it records the embedded
    /// layers whose CI was observed in the first coded extended layer unit of the current
    /// coded video sequence (the CELU in the CVS's first temporal unit, § 7.3.6) and dedups
    /// the diagnostic per embedded layer. A CI in a later CELU of the same CVS for an embedded
    /// layer the first CELU lacked fires `celu/content-interpretation-not-in-first-celu`. Reset
    /// per coded video sequence in [`Self::start_cvs_for_xlayer`]. The contents-identity half
    /// of the same sentence is owned by `content-interpretation/repeated-ci-not-identical`
    /// (§ 6.14); this state owns only the presence half. See [`CiFirstCeluState`].
    ci_first_celu: [Option<CiFirstCeluState>; 32],
    /// The `(xlayer, mlayer)` content-interpretation OBUs observed in the CURRENT temporal
    /// unit, each with the byte offset of its first appearance (the diagnostic anchor). Cleared
    /// at every temporal-unit boundary. Resolved against the per-CVS [`Self::ci_first_celu`]
    /// state at the boundary (and at the end of the bitstream): the whole temporal unit
    /// containing a CLK belongs to the new coded video sequence (§ 7.3.6), so a CI's CELU
    /// membership is final only once the temporal unit (with any CLK) is complete — the
    /// presence judgment is therefore deferred to the boundary rather than fired eagerly at
    /// CI-observation time. See [`Self::resolve_ci_first_celu_for_tu`].
    ci_observed_in_tu: [[Option<ByteOffset>; 8]; 32],
    ci_observed_xlayers: XLayerSet,
    /// The § 7.23 reference-frame buffer state model, per extended layer (see
    /// [`ReferenceStateTracker`]). Updated at each completed frame's coded-frame
    /// boundary from the parsed `refresh_frame_flags` / `OrderHint` / dimensions
    /// (`ReferenceStateView::pending_ref_update` derives the grounded update kind), with
    /// all-slot poisoning whenever the refresh mask is unparsed and a grounded
    /// CLK reset at a new coded video sequence. The state is threaded into the
    /// frame-header parse input ([`FrameReferenceStateView`]) and gates the
    /// show-existing-frame slot-validity diagnostic (§ 6.17.2). Validator-derived: the
    /// buffers are written only in-band by the § 7.23 process, so the tracker never
    /// consults external HLS.
    reference_state: ReferenceStateTracker,
    reference_scratch: Box<ReferenceStateScratch>,
    /// The just-completed frame's pending § 7.23 update, deferred until the frame's
    /// coded-frame unit closes. § 7.23 runs at `decode_frame_wrapup` after the frame is
    /// decoded, so the update must land before any *later* frame's reference checks read
    /// the buffer but after the current frame's own reference checks. The pending update
    /// (and its OBU header) is committed when the segmenter reports the next frame
    /// `OpensNewUnit` for that layer, or at the end-of-bitstream flush (no trailing
    /// delimiter). `None` between a commit and the next frame's parse.
    pending_ref_update: Option<(ObuHeader, bool, FrameRefUpdate)>,
}

impl ValidatorContext {
    /// Observes one parsed OBU, updating context and emitting stateful diagnostics.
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
                state.qm.clear_qm_protected_at_temporal_delimiter();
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
            let observed = self.observe_frame_bearing_obu(obu, options, report);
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

    /// Flushes end-of-stream validator state. The end of the bitstream completes the
    /// final temporal unit (a coded video sequence continues "until the next closed
    /// random access point for that extended layer or the end of the bitstream",
    /// AV2 § 2), so the deferred cross-temporal-unit CVS-scoped diagnostics are
    /// flushed exactly as at a temporal-unit boundary — no CLK can arrive
    /// retroactively — and every scan-type scope retires, emitting the § 6.16.10
    /// unestablished-CI warning for scopes where no in-scope content interpretation
    /// ever established a non-zero `ci_scan_type_idc` (see
    /// [`ValidatorContext::flush_scan_type_scope`]). Called once by the validator
    /// after the last OBU.
    pub(crate) fn finish(&mut self, options: &ValidationOptions, report: &mut ValidationReport) {
        self.temporal_unit.finish(report);
        self.cvs.flush_completed_tu(report);
        let cmvs_window_before_completion = self.cmvs.current_cmvs_start_tu_index();
        self.cmvs.complete_temporal_unit(self.cvs.tu_index, report);
        self.resolve_deferred_doh_constraint(options, report);
        self.resolve_deferred_lcr_msdo_agreement(options, report);
        self.resolve_deferred_cmvs_boundary(options, report);
        self.resolve_global_lcr_group_agreement(self.cvs.tu_index, options, report);
        self.commit_annex_a_iop_pending(self.cvs.tu_index, options, report);
        self.flush_annex_a_iop_window(options, report);
        self.complete_msdo_temporal_unit(report);
        self.complete_rap_replay_tu(self.cvs.tu_index, options, report);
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

    /// Returns the per-extended-layer `FirstPictureInTU` — "the first frame unit in
    /// a coded extended layer unit in a temporal unit" (AV2 § 6.17.2): `true` until
    /// a frame-bearing OBU for `xlayer` is observed in the current temporal unit.
    pub(crate) fn first_picture_in_tu(&self, xlayer: ExtendedLayerId) -> bool {
        !self.frames_seen_in_tu.contains(xlayer)
    }
}
