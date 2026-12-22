// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! LCR, OPS, MSDO, and CMVS stateful layer checks.

use splot_core::headers::layer_config_record::{LcrEmbeddedLayerInfo, LcrSeqProfileTierLevelInfo};
use splot_core::hls_state::msdo::{MsdoLcrViolation, check_msdo_global_lcr_agreement};

use super::*;

pub(super) use splot_core::hls_state::cmvs::{CmvsState, MonotonicVerdict};
#[cfg(test)]
pub(super) use splot_core::hls_state::msdo::MsdoObservation;
pub(super) use splot_core::hls_state::msdo::{
    MsdoObserver, SubStreamCeiling, compute_substream_ceilings,
};
pub(super) use splot_core::hls_state::ops::{
    OpsExplicitEntry, OpsStore, OpsViolation, mlayer_closure_violation, ops_explicit_entries,
    tlayer_closure_violation, validate_ops_semantics,
};

pub(super) type CmvsTracker = splot_core::hls_state::cmvs::CmvsTracker<Diagnostic>;
pub(super) type OpsAvailabilityStore = OpsStore<OpsRecord>;

#[derive(Debug)]
pub(super) struct OpsRecord {
    pub(super) ops_id: u8,
    pub(super) ops_cnt: u8,
    /// `None` for a set from the options.
    pub(super) offset: Option<ByteOffset>,
    pub(super) entries: Vec<OpsExplicitEntry>,
}

#[derive(Debug, Clone)]
pub(super) struct GlobalLcrRecord {
    pub(super) info: std::sync::Arc<LcrGlobalInfo>,
    offset: ByteOffset,
    tu: u64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct LcrDetails {
    pub(super) maps: Option<(LcrEmbeddedLayerInfo, ByteOffset)>,
    pub(super) ptl: Option<(LcrSeqProfileTierLevelInfo, ByteOffset)>,
    pub(super) rep_info: Option<(LcrRepInfo, ByteOffset)>,
}

/// The layer configuration record that a sequence header selects.
#[derive(Debug)]
pub(super) struct LcrAssociation {
    pub(super) is_global: bool,
    id: u8,
    /// The id of the global record, or of the global record that the local one references.
    global_id: Option<u8>,
    /// `None` for a local record.
    pub(super) global: Option<GlobalLcrRecord>,
    details: LcrDetails,
}

/// The global record that the latest key frame of an extended layer selects.
#[derive(Debug)]
pub(super) struct GlobalLcrRef {
    tu: u64,
    id: Option<u8>,
    offset: Option<ByteOffset>,
}

/// The latest `OBU_MSDO` limits.
#[derive(Debug)]
pub(super) struct MsdoLimits {
    ceilings: [Option<SubStreamCeiling>; 32],
    doh_constraint: bool,
    offset: ByteOffset,
}

#[derive(Debug)]
pub(super) struct MsdoRecord {
    msdo: MultistreamDecoderOperation,
    offset: ByteOffset,
    tu: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct OperatingPointKey {
    pub(super) xlayer: ExtendedLayerId,
    ops_id: u8,
    op_index: u8,
}

/// The span in which the buffer delay sum of an operating point must not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OpsDelayScope {
    pub(super) cvs_epoch: u64,
    reset_generation: u64,
    targeted_reset_generation: u64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct OpsDelayRecord {
    sum: u64,
    pub(super) scope: OpsDelayScope,
    pub(super) tu: u64,
}

/// The buffer delay sum of the sequence header that an extended layer activated last.
#[derive(Debug, Clone, Copy)]
pub(super) struct SequenceDelay {
    sum: u64,
    cvs_epoch: u64,
    sequence_id: SequenceHeaderId,
}

/// A layer dependency check of one record against one sequence header.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct DependencyCheck {
    /// The [`seq_tag`] of the sequence header.
    pub(super) sequence: u64,
    kind: &'static str,
    record: u64,
    offset: ByteOffset,
    mlayer: u8,
}

fn lcr_key(x: ExtendedLayerId, seq: SequenceHeaderId, global: bool, id: u8, tag: u8) -> u64 {
    u64::from_le_bytes([x.get(), seq.get(), u8::from(global), id, tag, 0, 0, 0])
}
pub(super) fn seq_tag(x: ExtendedLayerId, seq: SequenceHeaderId) -> u64 {
    u64::from(x.get()) | (u64::from(seq.get()) << 8)
}

macro_rules! lcr_agree {
    ($once:expr, $rep:expr, $gid:expr, $goff:expr, $at:expr, $fld:expr, $id:expr; $($a:tt)+) => {
        if $once.insert(($id, u64::from($gid) | (u64::from($fld) << 8), $at.get(), $goff.get(), 0)) {
            $rep.push_fmt($crate::diagnostic::Severity::Error, $id, "6.8.2", $at, format_args!($($a)+));
        }
    };
}

macro_rules! ptl_checks {
    ($ctx:expr, $rep:expr, $x:expr, $sid:expr, $is_g:expr, $lid:expr, $off:expr, $sc:expr; $($f:expr, $id:expr, $hv:expr, $lm:expr, $hn:expr, $ln:expr;)*) => {{
        let (xv, sv) = ($x.get(), $sid.get());
        $(
            let (hv, lm): (u32, u32) = ($hv, $lm);
            check_err!(hv > lm && $ctx.once.insert(($id, lcr_key($x, $sid, $is_g, $lid, $f), $off.get(), u64::from(lm), u64::from(hv))) => $rep, $off, $id, "6.8.5"; "sequence header {sv} activated for extended layer {xv} has {} {hv}, exceeding the activated {} layer configuration record {}'s {}[{xv}] = {lm} (§ 6.8.5)", $hn, $sc, $lid, $ln);
        )*
    }};
}

macro_rules! rep_checks {
    ($emit:expr; $($f:expr, $lv:expr, $hv:expr, $ln:expr, $hn:expr;)*) => {
        $($emit($f, $lv, $hv, $ln, $hn);)*
    };
}

impl ValidatorContext {
    pub(super) fn observe_lcr(
        &mut self,
        obu: &ObuEnvelope<'_>,
        rec: &LayerConfigurationRecord,
        rep: &mut ValidationReport,
    ) {
        let (x, off) = (obu.header.extended_layer_id, obu.offset);
        match rec {
            LayerConfigurationRecord::Global(info) => {
                let gid = info.global_config_record_id;
                self.cmvs.note_global_lcr_present();
                self.iop.pending.anchor = Some(off);
                if let Some(s) = self.hls.glcr_maps.get_mut(usize::from(gid)) {
                    *s = Some(info.xlayer_map);
                }
                self.rap
                    .note_resend(RapHlsKey::Lcr(GLOBAL_XLAYER_ID.get(), gid), x);
                if let Some(s) = self.glcr_recs.get_mut(usize::from(gid)) {
                    *s = Some(GlobalLcrRecord {
                        info: std::sync::Arc::new(info.clone()),
                        offset: off,
                        tu: self.cvs.tu_index,
                    });
                }
                self.hls.glcr_details.retain(|(id, _), _| *id != gid);
                for p in &info.seq_ptl_infos {
                    self.hls
                        .glcr_details
                        .entry((gid, ExtendedLayerId::from_bits(p.xlayer_id)))
                        .or_default()
                        .ptl = Some((*p, off));
                }
                for p in &info.payloads {
                    let e = self
                        .hls
                        .glcr_details
                        .entry((gid, ExtendedLayerId::from_bits(p.xlayer_id)))
                        .or_default();
                    if let Some(emb) = &p.xlayer_info.embedded_layer_info {
                        e.maps = Some((emb.clone(), off));
                    }
                    if let Some(r) = &p.xlayer_info.rep_info {
                        e.rep_info = Some((*r, off));
                    }
                }
            }
            LayerConfigurationRecord::Local(info) => {
                self.iop.pending.local_lcr = true;
                if info.global_id != 0 {
                    if self.hls.glcr_map(info.global_id).is_some() {
                        self.rap.note_ref(
                            RapHlsKey::Lcr(GLOBAL_XLAYER_ID.get(), info.global_id),
                            x,
                            off,
                        );
                    } else {
                        emit_err!(rep, off, "lcr/global-lcr-unavailable", "7.3.8.3"; "local layer configuration record for obu_xlayer_id {} references lcr_global_id {}, but no global layer configuration record with that id is available in-band (external HLS is disabled)", x.get(), info.global_id);
                    }
                }
                if let Some(aid) = info.local_atlas_id {
                    if aid < 8 && (self.hls.local_atlases[usize::from(x.get())] & (1u8 << aid)) != 0
                    {
                        self.rap.note_ref(RapHlsKey::Atlas(x.get(), aid), x, off);
                    } else {
                        emit_err!(rep, off, "atlas/local-atlas-unavailable", "7.3.8.4"; "local layer configuration record for obu_xlayer_id {} references lcr_local_atlas_id {}, but no local atlas segment OBU with that id is available in-band for that extended layer (external HLS is disabled)", x.get(), aid);
                    }
                }
                self.hls
                    .llcr_parents
                    .insert((x, info.local_id), info.global_id);
                self.rap
                    .note_resend(RapHlsKey::Lcr(x.get(), info.local_id), x);
                self.hls.llcr_details.remove(&(x, info.local_id));
                let d = LcrDetails {
                    maps: info
                        .xlayer_info
                        .embedded_layer_info
                        .clone()
                        .map(|e| (e, off)),
                    ptl: info.seq_ptl_info.map(|p| (p, off)),
                    rep_info: info.xlayer_info.rep_info.map(|r| (r, off)),
                };
                if d.maps.is_some() || d.ptl.is_some() || d.rep_info.is_some() {
                    self.hls.llcr_details.insert((x, info.local_id), d);
                }
            }
            _ => {}
        }
    }

    pub(super) fn check_seq_lcr_ref(
        &self,
        obu: &ObuEnvelope<'_>,
        id: u8,
        rep: &mut ValidationReport,
    ) {
        let x = obu.header.extended_layer_id;
        if id == 0 || self.hls.llcr_parents.contains_key(&(x, id)) {
            return;
        }
        if let Some(xm) = self.hls.glcr_map(id) {
            let bit = x.get();
            check_err!(bit < 31 && xm & (1u32 << bit) == 0 => rep, obu.offset, "lcr/global-xlayer-map-missing-xlayer", "6.4.1"; "sequence header for obu_xlayer_id {bit} references global layer configuration record {id} via seq_lcr_id, but that xlayer is not set in its lcr_xlayer_map (0x{xm:08x})");
        } else {
            emit_err!(rep, obu.offset, "hls/unavailable-layer-configuration-record", "7.3.8.3"; "sequence header references seq_lcr_id {id}, but no local layer configuration record in obu_xlayer_id {} and no global layer configuration record with that id is available in-band (external HLS is disabled)", x.get());
        }
    }

    fn activated_glcr_where(
        &self,
        accept: impl Fn(ExtendedLayerId, &GlobalLcrRecord) -> bool,
    ) -> Option<(u8, &GlobalLcrRecord)> {
        self.confirmed_x.iter().find_map(|x| {
            let (sid, _) = self.agreement_activation_for(x)?;
            let a = self.lcr_assoc.get(&(x, sid)).filter(|a| a.is_global)?;
            let rec = a.global.as_ref()?;
            accept(x, rec).then_some((a.id, rec))
        })
    }

    pub(super) fn activate_glcr_ref(&mut self, x: ExtendedLayerId, seq: SequenceHeaderId) {
        self.glcr_keys_in_tu |= 1 << x.get();
        let a = self.lcr_assoc.get(&(x, seq));
        self.active_glcr_ref[usize::from(x.get())] = Some(GlobalLcrRef {
            tu: self.cvs.tu_index,
            id: a.and_then(|a| a.global_id),
            offset: a.and_then(|a| a.global.as_ref()).map(|r| r.offset),
        });
    }

    pub(super) fn resolve_glcr_group_agreement(&mut self, tu: u64, rep: &mut ValidationReport) {
        let keys = core::mem::take(&mut self.glcr_keys_in_tu);
        let facts = opt_or!(self.cmvs.last_completed);
        let act_g = keys != 0
            && self
                .active_glcr_ref
                .iter()
                .flatten()
                .any(|a| a.tu == tu && a.offset.is_some());
        let msdo_start = self
            .cmvs
            .current_cmvs_start_tu_index()
            .filter(|_| self.cmvs.committed_inside());
        if facts.has_clk && !facts.msdo_present && !act_g {
            (self.glcr_group_start, self.glcr_mismatches) = (None, 0);
            return;
        }
        if facts.was_inside_before && msdo_start == Some(tu) {
            (self.glcr_group_start, self.glcr_mismatches) = (act_g.then_some(tu), 0);
        }
        if act_g && self.glcr_group_start.is_none() {
            self.glcr_group_start = Some(msdo_start.unwrap_or(tu));
        }
        let start = opt_or!(self.glcr_group_start);
        if keys == 0 && !facts.msdo_present {
            return;
        }
        let decl = self
            .msdo_max
            .as_ref()
            .filter(|_| self.cmvs.state == CmvsState::Inside);
        let in_grp = self.active_glcr_ref.iter().zip(0u8..).filter_map(|(a, x)| {
            a.as_ref()
                .filter(|a| {
                    a.tu >= start && decl.is_none_or(|m| m.ceilings[usize::from(x)].is_some())
                })
                .map(|a| (x, a))
        });
        let (exp, off) = opt_or!(in_grp.clone().find_map(|(_, a)| a.id.zip(a.offset)));
        let mut mis = 0;
        for (x, a) in in_grp {
            if a.id != Some(exp) {
                let bit = 1 << x;
                mis |= bit;
                check_err!(self.glcr_mismatches & bit == 0 => rep, off, "lcr/global-reference-mismatch", "6.8.2"; "Extended layer {x} references global LCR {}. Expected global LCR {exp}.", a.id.map_or_else(|| "none".to_owned(), |id| format!("{id}")));
            }
        }
        self.glcr_mismatches = mis;
    }

    fn check_lcr_msdo_agreement(
        once: &mut ReportedChecks,
        gid: u8,
        g: &GlobalLcrRecord,
        msdo: &MultistreamDecoderOperation,
        moff: ByteOffset,
        rep: &mut ValidationReport,
    ) {
        use MsdoLcrViolation as V;
        macro_rules! agree_map {
            ($v:expr; $($p:pat => $fld:expr, $id:expr, ($($a:tt)+);)* @tail $($t:tt)*) => {
                match $v {
                    $($p => lcr_agree!(once, rep, gid, g.offset, moff, $fld, $id; $($a)+),)*
                    $($t)*
                }
            };
        }
        check_msdo_global_lcr_agreement(msdo, &g.info, |v| {
            agree_map! { v;
                V::StreamCountMismatch { msdo_count: mc, lcr_count: lc } => 0u32, "lcr/msdo-stream-count-mismatch", ("§ 6.8.2: the OBU_MSDO declares num_streams_minus_2 + 2 = {mc} but the activated global layer configuration record {gid} has LcrMaxNumXLayerCount = {lc} (the set-bit count of lcr_xlayer_map); they must be equal");
                V::SubXLayerNotInLcr { sub_xlayer_id: sx } => u32::from(sx), "lcr/msdo-sub-xlayer-not-in-lcr", ("§ 6.8.2: the OBU_MSDO names sub_xlayer_id {sx} but it is not a set bit of the activated global layer configuration record {gid}'s lcr_xlayer_map (LcrXLayerID[]); every sub_xlayer_id must be in LcrXLayerID[]");
                V::DohFlagMismatch { msdo: m, lcr: l } => 0u32, "lcr/msdo-doh-flag-mismatch", ("§ 6.8.2: multistream_doh_constraint_flag ({}) differs from the activated global layer configuration record {gid}'s lcr_doh_constraint_flag ({}); they must be equal", u8::from(m), u8::from(l));
                V::AggregateConfigProfileMismatch { profile_idc: p, config_idc: c } => 100u32, "lcr/msdo-aggregate-mismatch", ("§ 6.8.2: multistream_profile_idc ({p}) is not consistent with the activated global layer configuration record {gid}'s lcr_config_idc ({c}) per Annex A.3 Table A.6");
                V::AggregateInteropMismatch { iop, max_interop: mi } => 101u32, "lcr/msdo-aggregate-mismatch", ("§ 6.8.2: the interoperability point ({iop}) of multistream_profile_idc ({}) per Annex A.2 Table A.1 differs from the activated global layer configuration record {gid}'s lcr_max_interop ({mi})", msdo.multistream_profile_idc.get());
                V::AggregateLevelMismatch { msdo: m, lcr: l } => 102u32, "lcr/msdo-aggregate-mismatch", ("§ 6.8.2: multistream_level_idx ({m}) differs from the activated global layer configuration record {gid}'s lcr_aggregate_level_idx ({l})");
                V::AggregateTierMismatch { msdo: m, lcr: l } => 103u32, "lcr/msdo-aggregate-mismatch", ("§ 6.8.2: multistream_tier ({m}) differs from the activated global layer configuration record {gid}'s lcr_max_tier_flag ({})", u8::from(l));
                @tail
                V::SubStreamPtlMissing { .. } => {}
                V::SubStreamPtlMismatch { sub_index, sub_xlayer_id: sx, .. } => {
                    if let (Some(sub), Some(ptl)) = (msdo.sub_streams().get(sub_index), g.info.seq_ptl_infos.iter().find(|p| p.xlayer_id == sx)) {
                        lcr_agree!(once, rep, gid, g.offset, moff, u32::from(sx), "lcr/msdo-substream-ptl-mismatch"; "§ 6.8.2: for sub_xlayer_id {sx}, the OBU_MSDO's (sub_stream_max_profile, sub_stream_max_level, sub_stream_max_tier) = ({}, {}, {}) must equal the activated global layer configuration record {gid}'s (lcr_seq_profile_idc, lcr_max_level_idx, lcr_tier_flag) = ({}, {}, {})", sub.sub_stream_max_profile, sub.sub_stream_max_level, sub.sub_stream_max_tier, ptl.seq_profile_idc.get(), ptl.max_level_idx, u8::from(ptl.tier_flag));
                    }
                }
            }
        });
    }

    pub(super) fn snapshot_lcr_assoc(&mut self, x: ExtendedLayerId, sid: SequenceHeaderId, id: u8) {
        let assoc = if id == 0 {
            None
        } else if let Some(&p) = self.hls.llcr_parents.get(&(x, id)) {
            let details = self
                .hls
                .llcr_details
                .get(&(x, id))
                .cloned()
                .unwrap_or_default();
            Some(LcrAssociation {
                is_global: false,
                id,
                global_id: (p != 0).then_some(p),
                global: None,
                details,
            })
        } else if self.hls.glcr_map(id).is_some() {
            let global = self
                .glcr_recs
                .get(usize::from(id))
                .and_then(Option::as_ref)
                .cloned();
            let details = self
                .hls
                .glcr_details
                .get(&(id, x))
                .cloned()
                .unwrap_or_default();
            Some(LcrAssociation {
                is_global: true,
                id,
                global_id: Some(id),
                global,
                details,
            })
        } else {
            None
        };
        if let Some(a) = assoc {
            self.lcr_assoc.insert((x, sid), a);
        } else {
            self.lcr_assoc.remove(&(x, sid));
        }
    }

    pub(super) fn check_activated_lcr(&mut self, x: ExtendedLayerId, rep: &mut ValidationReport) {
        let (sid, g) = opt_or!(self.confirmed_activation_for(x));
        let assoc = opt_or!(self.lcr_assoc.get(&(x, sid)));
        let (is_g, lid, xv, sv) = (assoc.is_global, assoc.id, x.get(), sid.get());
        let scope = if is_g { "global" } else { "local" };
        let (hw, hh) = (g.max_frame_width.get(), g.max_frame_height.get());
        if let Some((ref maps, off)) = assoc.details.maps {
            let (st, bk) = (seq_tag(x, sid), lcr_key(x, sid, is_g, lid, 0));
            if let Some((c, r)) = mlayer_closure_violation(maps.mlayer_map, g.mlayer_dependency_map)
            {
                check_err!(self.dep_once.insert(DependencyCheck { sequence: st, kind: "dep_lcr_m", record: bk, offset: off, mlayer: 0 }) => rep, off, "lcr/mlayer-dependency-missing", "6.8.9"; "activated {scope} layer configuration record {lid} includes embedded layer {c} but not embedded layer {r} for extended layer {xv}, which the activated sequence header {sv}'s MLayerDependencyMap[{c}][{r}] requires");
            }
            for layer in &maps.layers {
                let m = layer.mlayer_index;
                if let Some((c, r)) =
                    tlayer_closure_violation(m, layer.tlayer_map, &g.tlayer_dependency_map)
                {
                    check_err!(self.dep_once.insert(DependencyCheck { sequence: st, kind: "dep_lcr_t", record: bk, offset: off, mlayer: m }) => rep, off, "lcr/tlayer-dependency-missing", "6.8.9"; "activated {scope} layer configuration record {lid} includes temporal layer {c} of embedded layer {m} but not temporal layer {r} for extended layer {xv}, which the activated sequence header {sv}'s TLayerDependencyMap[{m}][{c}][{r}] requires");
                }
                for (iw, val, max, dim) in [
                    (true, layer.max_expected_width, hw, "width"),
                    (false, layer.max_expected_height, hh, "height"),
                ] {
                    if let Some(v) = val {
                        check_err!(v > max && self.once.insert(("lcr/max-expected-dims-exceed-sequence-max", lcr_key(x, sid, is_g, lid, m * 2 + u8::from(iw)), off.get(), u64::from(v), u64::from(max))) => rep, off, "lcr/max-expected-dims-exceed-sequence-max", "6.8.9"; "activated {scope} layer configuration record {lid}'s expected dimension for extended layer {xv} exceeds the maximum from sequence header {sv} activated for that layer: lcr_max_expected_{dim}[{m}] {v} > max_frame_{dim}_minus_1 + 1 = {max} (§ 6.8.9)");
                    }
                }
            }
        }
        if let Some((ptl, off)) = assoc.details.ptl {
            ptl_checks! { self, rep, x, sid, is_g, lid, off, scope;
                0, "lcr/ptl-profile-exceeds-max", u32::from(g.seq_profile_idc.get()), u32::from(ptl.seq_profile_idc.get()), "seq_profile_idc", "lcr_seq_profile_idc";
                1, "lcr/ptl-level-exceeds-max", u32::from(g.seq_level_idx.get()), u32::from(ptl.max_level_idx), "seq_level_idx", "lcr_max_level_idx";
                2, "lcr/ptl-tier-exceeds-max", u32::from(matches!(g.seq_tier, Tier::High)), u32::from(ptl.tier_flag), "seq_tier", "lcr_tier_flag";
                3, "lcr/ptl-mlayer-count-exceeds-max", u32::from(g.seq_max_mlayer_count.get()), u32::from(ptl.max_mlayer_count), "seq_max_mlayer_cnt_minus_1 + 1", "lcr_max_mlayer_count";
            }
        }
        if let Some((ref r, off)) = assoc.details.rep_info {
            let mut emit = |f: u8, lv: u32, hv: u32, ln: &str, hn: &str| {
                check_err!(lv != hv && self.once.insert(("lcr/rep-info-mismatch", lcr_key(x, sid, is_g, lid, f), off.get(), u64::from(lv), u64::from(hv))) => rep, off, "lcr/rep-info-mismatch", "6.8.8"; "activated {scope} layer configuration record {lid}'s rep info for extended layer {xv} disagrees with sequence header {sv} activated for that layer: {ln} {lv} != {hn} {hv} (§ 6.8.8)");
            };
            rep_checks! { emit;
                0, r.max_pic_width, hw, "lcr_max_pic_width", "max_frame_width_minus_1 + 1 =";
                1, r.max_pic_height, hh, "lcr_max_pic_height", "max_frame_height_minus_1 + 1 =";
            }
            if let Some(fmt) = r.format_info {
                rep_checks! { emit;
                    2, fmt.bit_depth_idc, u32::from(g.bit_depth_idc.get()), "lcr_bit_depth_idc", "bit_depth_idc";
                    3, fmt.chroma_format_idc, u32::from(g.chroma_format_idc.get()), "lcr_chroma_format_idc", "chroma_format_idc";
                }
            }
            emit(
                4,
                u32::from(r.cropping_window.is_some()),
                u32::from(g.seq_cropping_window_present_flag),
                "lcr_cropping_window_present_flag",
                "seq_cropping_window_present_flag",
            );
            if let Some(lcr) = r.cropping_window {
                let c = g.cropping_window;
                rep_checks! { emit;
                    5, lcr.left, c.left, "lcr_cropping_win_left_offset", "seq_cropping_win_left_offset";
                    6, lcr.right, c.right, "lcr_cropping_win_right_offset", "seq_cropping_win_right_offset";
                    7, lcr.top, c.top, "lcr_cropping_win_top_offset", "seq_cropping_win_top_offset";
                    8, lcr.bottom, c.bottom, "lcr_cropping_win_bottom_offset", "seq_cropping_win_bottom_offset";
                }
            }
        }
    }

    pub(super) fn observe_ops(
        &mut self,
        obu: &ObuEnvelope<'_>,
        ops: &OperatingPointSet,
        rep: &mut ValidationReport,
    ) {
        self.check_ops_semantics(obu, ops, rep);
        check_ops_level_tier_value_space(obu, ops, rep);
        self.check_ops_delay_sums(obu, ops, rep);
        let entries = ops_explicit_entries(ops);
        for e in &entries {
            if let Some((id, g)) = self.agreement_activation_for(e.xlayer_id) {
                Self::check_ops_entry(&mut self.dep_once, obu.offset, ops.ops_id, e, id, &g, rep);
            }
        }
        let defines = ops.ops_cnt > 0;
        self.ops.apply(
            ops.xlayer_id,
            ops.ops_id,
            ops.reset_flag,
            defines.then_some(OpsRecord {
                ops_id: ops.ops_id,
                ops_cnt: ops.ops_cnt,
                offset: Some(obu.offset),
                entries,
            }),
        );
        if defines {
            self.rap.note_resend(
                RapHlsKey::Ops(ops.xlayer_id.get(), ops.ops_id),
                obu.header.extended_layer_id,
            );
        }
    }

    pub(super) fn check_ops_semantics(
        &self,
        obu: &ObuEnvelope<'_>,
        ops: &OperatingPointSet,
        rep: &mut ValidationReport,
    ) {
        use OpsViolation as V;
        validate_ops_semantics(
            ops,
            |id| self.ops.get(ops.xlayer_id, id).map(|r| r.ops_cnt),
            |v| {
                match_err! { v => rep, obu.offset;
                    V::LocalReservedBits { xlayer_id: x, bits } => "ops/local-reserved-bits-nonzero", "6.10.2", ("local operating point set for obu_xlayer_id {x} has ops_reserved_2bits {bits}, which must be 0");
                    V::ReservedMlayerInfoIdc { ops_id: id } => "ops/mlayer-info-idc-reserved", "6.10.2", ("global operating point set {id} has ops_mlayer_info_idc == 3, which is reserved");
                    V::PayloadSizeMismatch { ops_id: id, payload_index: pi, declared: d, computed: c } => "ops/payload-size-mismatch", "6.10.2", ("ops_data_size declares {d} byte(s) for OPS {id} payload index {pi}, but {c} byte(s) were parsed");
                    V::PtlReservedBits { ops_id: id, payload_index: pi, xlayer_id: x, bits } => "ops/ptl-reserved-bits-nonzero", "6.10.4", ("ops_ptl_reserved_2bits is {bits} for OPS {id} payload index {pi} extended layer {x}, which must be 0");
                    V::InheritedOpIndexOutOfRange { ops_id: id, xlayer_id: x, ref_ops_id: ri, ref_op_index: ro, .. } => "ops/inherited-op-index-out-of-range", "6.10.2", ("OPS {id} payload extended layer {x} inherits from ops_embedded_ops_id {ri} ops_embedded_op_index {ro}, which is out of range for the referenced operating point set");
                }
            },
        );
    }

    pub(super) fn check_ops_entry(
        deps: &mut Reported<DependencyCheck>,
        off: ByteOffset,
        ops_id: u8,
        e: &OpsExplicitEntry,
        sid: SequenceHeaderId,
        g: &SequenceHeaderGeneral,
        rep: &mut ValidationReport,
    ) {
        let (st, ok, pi, x, sv) = (
            seq_tag(e.xlayer_id, sid),
            (u64::from(ops_id) << 32) | u64::from(e.payload_index),
            e.payload_index,
            e.xlayer_id.get(),
            sid.get(),
        );
        if let Some((c, r)) = mlayer_closure_violation(e.info.mlayer_map, g.mlayer_dependency_map) {
            check_err!(deps.insert(DependencyCheck { sequence: st, kind: "dep_ops_m", record: ok, offset: off, mlayer: 0 }) => rep, off, "ops/mlayer-dependency-missing", "6.10.7"; "OPS {ops_id} operating point {pi} for extended layer {x} includes embedded layer {c} but not embedded layer {r}, which the activated sequence header {sv}'s MLayerDependencyMap[{c}][{r}] requires");
        }
        for &(m, tmask) in &e.info.tlayer_maps {
            if let Some((c, r)) = tlayer_closure_violation(m, tmask, &g.tlayer_dependency_map) {
                check_err!(deps.insert(DependencyCheck { sequence: st, kind: "dep_ops_t", record: ok, offset: off, mlayer: m }) => rep, off, "ops/tlayer-dependency-missing", "6.10.7"; "OPS {ops_id} operating point {pi} for extended layer {x} includes temporal layer {c} of embedded layer {m} but not temporal layer {r}, which the activated sequence header {sv}'s TLayerDependencyMap[{m}][{c}][{r}] requires");
            }
        }
    }

    fn check_ops_delay_sums(
        &mut self,
        obu: &ObuEnvelope<'_>,
        ops: &OperatingPointSet,
        rep: &mut ValidationReport,
    ) {
        let scope = OpsDelayScope {
            cvs_epoch: self.cvs.gen_epoch(ops.xlayer_id),
            reset_generation: self.ops.effective_reset_generation(ops.xlayer_id)
                + u64::from(ops.reset_flag),
            targeted_reset_generation: self
                .ops
                .targeted_reset_generation(ops.xlayer_id, ops.ops_id),
        };
        let (started, tu) = (scope.cvs_epoch > 0, self.cvs.tu_index);
        if ops.ops_cnt > 0 && !self.ops_delay.is_empty() {
            let mask = ops
                .payloads
                .iter()
                .filter(|p| p.decoder_model_info.is_some() && p.index < 32)
                .fold(0u32, |m, p| m | (1u32 << p.index));
            self.ops_delay.retain(|k, _| {
                k.xlayer != ops.xlayer_id
                    || k.ops_id != ops.ops_id
                    || (k.op_index < 32 && (mask & (1u32 << k.op_index)) != 0)
            });
        }
        for p in &ops.payloads {
            let Some(info) = &p.decoder_model_info else {
                continue;
            };
            let sum = u64::from(info.decoder_buffer_delay) + u64::from(info.encoder_buffer_delay);
            let key = OperatingPointKey {
                xlayer: ops.xlayer_id,
                ops_id: ops.ops_id,
                op_index: p.index,
            };
            if let Some(prev) = self.ops_delay.get(&key).copied()
                && prev.sum != sum
            {
                if prev.scope == scope {
                    let diag = ops_delay_diag(true, key, prev.sum, sum, obu.offset);
                    if started {
                        self.cvs.defer_or_emit_rep(
                            ops.xlayer_id,
                            prev.tu,
                            diag,
                            Some(ops_delay_diag(false, key, prev.sum, sum, obu.offset)),
                            rep,
                        );
                    } else if prev.tu == tu && !ops.xlayer_id.is_global() {
                        self.cvs.defer(ops.xlayer_id, false, diag, None, 0);
                    }
                } else {
                    rep.push(ops_delay_diag(false, key, prev.sum, sum, obu.offset));
                }
            }
            self.ops_delay
                .insert(key, OpsDelayRecord { sum, scope, tu });
        }
    }

    pub(super) fn check_seq_delay_sum(
        &mut self,
        x: ExtendedLayerId,
        off: ByteOffset,
        rep: &mut ValidationReport,
    ) {
        let (sid, g) = opt_or!(self.agreement_activation_for(x));
        let xi = usize::from(x.get());
        let Some(info) = g.decoder_model_info else {
            self.seq_delay[xi] = None;
            return;
        };
        let (sum, ep) = (
            u64::from(info.decoder_buffer_delay) + u64::from(info.encoder_buffer_delay),
            self.cvs.gen_epoch(x),
        );
        if let Some(prev) = self.seq_delay[xi] {
            check_warn!(prev.cvs_epoch != ep && prev.sum != sum => rep, off, "decoder-model/buffer-delay-sum-changed-across-cvs", "6.4.13"; "the activated sequence header for extended layer {} changes its decoder_buffer_delay + encoder_buffer_delay sum from {} (sequence header {}) to {sum} (sequence header {}) across a coded-video-sequence boundary; the § 6.4.13 \"video sequence\" scope is unspecified, so this finding is advisory under the broad reading", x.get(), prev.sum, prev.sequence_id.get(), sid.get());
        }
        self.seq_delay[xi] = Some(SequenceDelay {
            sum,
            cvs_epoch: ep,
            sequence_id: sid,
        });
    }

    pub(super) fn observe_brt(
        &mut self,
        obu: &ObuEnvelope<'_>,
        brt: &splot_core::headers::buffer_removal_timing::BufferRemovalTiming,
        rep: &mut ValidationReport,
    ) {
        let (id, cnt) = opt_or!(brt.ops_reference());
        let x = obu.header.extended_layer_id;
        if let Some(ops) = self.ops.get(x, id) {
            self.rap
                .note_ref(RapHlsKey::Ops(x.get(), id), x, obu.offset);
            if cnt != ops.ops_cnt {
                let def = ops.offset.map_or_else(
                    || "supplied externally".to_owned(),
                    |o| format!("defined at byte {o}"),
                );
                emit_err!(rep, obu.offset, "brt/ops-count-mismatch", "6.11"; "OBU_BUFFER_REMOVAL_TIMING references ops_id {id} for obu_xlayer_id {} with br_ops_cnt {cnt}, but the active operating point set ({def}) has ops_cnt {}", x.get(), ops.ops_cnt);
            }
        } else {
            emit_err!(rep, obu.offset, "brt/unavailable-operating-point-set", "7.3.8.5"; "OBU_BUFFER_REMOVAL_TIMING references ops_id {id} for obu_xlayer_id {}, but no operating point set with that id is available in-band or declared as external HLS", x.get());
        }
    }

    pub(super) fn complete_msdo_tu(&mut self, rep: &mut ValidationReport) {
        self.allocs.complete_tu(self.msdo_tu_rap, rep);
        let rap = core::mem::take(&mut self.msdo_tu_rap);
        for (fp, off) in core::mem::take(&mut self.msdo_tu_fps) {
            check_err!(!rap && self.msdo_prev_fp.is_some_and(|p| p != fp) => rep, off, "msdo/non-rap-not-identical", "7.3.8.2"; "an OBU_MSDO in a temporal unit that is not a random access point (it contains no CLK / OLK / RAS OBU, § 7.4.1) differs from the previous OBU_MSDO; § 7.3.8.2 requires a non-random-access-point OBU_MSDO to be identical to the previous OBU_MSDO");
            self.msdo_prev_fp = Some(fp);
        }
    }

    pub(super) fn observe_msdo(
        &mut self,
        obu: &ObuEnvelope<'_>,
        msdo: Option<MultistreamDecoderOperation>,
        rep: &mut ValidationReport,
    ) {
        (self.allocs.saw_msdo, self.allocs.latest) = (true, msdo);
        let msdo = opt_or!(msdo);
        self.cmvs.note_msdo(self.msdo.observe(&msdo));
        let best = self
            .iop
            .pending
            .msdo
            .map_or(msdo.num_streams(), |(p, _)| p.max(msdo.num_streams()));
        (self.iop.pending.msdo, self.iop.pending.msdo_prof) = (
            Some((best, obu.offset)),
            Some(msdo.multistream_profile_idc.get()),
        );
        self.msdo_tu_fps
            .push((payload_fingerprint(obu.payload), obu.offset));
        let (ceilings, _) = compute_substream_ceilings(&msdo);
        if !self.msdo_snaps.iter().any(|s| s.offset == obu.offset) {
            let snapshot = MsdoRecord {
                msdo,
                offset: obu.offset,
                tu: self.cvs.tu_index,
            };
            push_recent(&mut self.msdo_snaps, 0, snapshot);
        }
        self.msdo_max = Some(MsdoLimits {
            ceilings,
            doh_constraint: msdo.multistream_doh_constraint_flag,
            offset: obu.offset,
        });
        for x in self.confirmed_x.iter() {
            self.check_substream_max(x, rep);
        }
    }

    pub(super) fn check_substream_max(&mut self, x: ExtendedLayerId, rep: &mut ValidationReport) {
        let limits = opt_or!(self.msdo_max.as_ref());
        let c = opt_or!(limits.ceilings[usize::from(x.get())]);
        let moff = limits.offset;
        let (sid, g) = opt_or!(self.confirmed_activation_for(x));
        let anchor = self
            .parser
            .sequence(x, sid)
            .and_then(|s| s.offset)
            .unwrap_or(moff);
        let tag = u64::from_le_bytes([
            x.get(),
            sid.get(),
            c.max_profile,
            c.max_level,
            c.max_tier,
            0,
            0,
            0,
        ]);
        if !self
            .once
            .insert(("msdo_sub", tag, self.cvs.gen_epoch(x), annex_a_fp(&g), 0))
        {
            return;
        }
        check_err!(g.seq_profile_idc.get() > c.max_profile => rep, anchor, "msdo/substream-profile-exceeds-max", "6.6"; "the sequence header activated for sub-stream obu_xlayer_id {} has seq_profile_idc {}, exceeding the MSDO's sub_stream_max_profile {} for that sub-stream (§ 6.6)", x.get(), g.seq_profile_idc.get(), c.max_profile);
        check_err!(g.seq_level_idx.get() > c.max_level => rep, anchor, "msdo/substream-level-exceeds-max", "6.6"; "the sequence header activated for sub-stream obu_xlayer_id {} has seq_level_idx {}, exceeding the MSDO's sub_stream_max_level {} for that sub-stream (§ 6.6)", x.get(), g.seq_level_idx.get(), c.max_level);
        let tier = u8::from(matches!(g.seq_tier, Tier::High));
        check_err!(tier > c.max_tier => rep, anchor, "msdo/substream-tier-exceeds-max", "6.6"; "the sequence header activated for sub-stream obu_xlayer_id {} has seq_tier {tier}, exceeding the MSDO's sub_stream_max_tier {} for that sub-stream (§ 6.6)", x.get(), c.max_tier);
    }

    pub(super) fn doh_flag_active(&self, before: Option<u64>) -> bool {
        let win = self.cmvs.current_cmvs_start_tu_index().or(before);
        self.msdo_max.as_ref().is_some_and(|m| m.doh_constraint)
            || win.is_some_and(|s| {
                self.activated_glcr_where(|_, r| r.tu >= s)
                    .is_some_and(|(_, r)| r.info.doh_constraint_flag)
            })
    }

    pub(super) fn resolve_deferred_cmvs_checks(&mut self, rep: &mut ValidationReport) {
        if self.cmvs.committed_inside()
            && let Some(limits) = &self.msdo_max
            && !limits.doh_constraint
        {
            for x in self.confirmed_x_in_cmvs().iter() {
                if let Some((sid, g)) = self.confirmed_activation_for(x) {
                    check_err!(!g.monotonic_output_order_flag && self.once.insert(("msdo_doh", seq_tag(x, sid), self.cvs.gen_epoch(x), 0, 0)) => rep, limits.offset, "msdo/doh-constraint-required", "6.6"; "the sequence header activated for extended layer {} has monotonic_output_order_flag == 0 inside a coded multistream video sequence, but the MSDO's multistream_doh_constraint_flag == 0; § 6.6 requires multistream_doh_constraint_flag == 1 when any activated sequence header has monotonic_output_order_flag == 0", x.get());
                }
            }
        }
        if let Some(start) = self.cmvs.current_cmvs_start_tu_index() {
            self.msdo_snaps.retain(|s| s.tu >= start);
            if let Some((gid, g)) = self
                .activated_glcr_where(|_, r| r.tu >= start)
                .map(|(id, r)| (id, r.clone()))
            {
                for s in &self.msdo_snaps {
                    Self::check_lcr_msdo_agreement(&mut self.once, gid, &g, &s.msdo, s.offset, rep);
                }
                if !g.info.doh_constraint_flag {
                    for x in self.confirmed_x_in_cmvs().iter() {
                        if let Some((sid, sg)) = self.active_general_for(x)
                            && !sg.monotonic_output_order_flag
                        {
                            let anchor = self
                                .parser
                                .sequence(x, sid)
                                .and_then(|s| s.offset)
                                .unwrap_or(g.offset);
                            let xv = x.get();
                            lcr_agree!(self.once, rep, gid, g.offset, anchor, u32::from(xv), "lcr/doh-constraint-required"; "§ 6.8.2: the sequence header activated for extended layer {xv} has monotonic_output_order_flag == 0 inside a coded multistream video sequence, but the activated global layer configuration record {gid}'s lcr_doh_constraint_flag == 0; § 6.8.2 requires lcr_doh_constraint_flag == 1 when any activated sequence header has monotonic_output_order_flag == 0");
                        }
                    }
                }
            }
        }
        if self.cmvs.last_completed_is_boundary_divergence_candidate()
            && let (Some(moff), Some(btu)) = (
                self.msdo_max.as_ref().map(|m| m.offset),
                self.cmvs.last_completed_tu_index(),
            )
            && let Some((gid, goff)) = self
                .activated_glcr_where(|x, _| self.confirmed_tu[usize::from(x.get())] == Some(btu))
                .map(|(id, g)| (id, g.offset))
        {
            check_err!(self.once.insert(("cmvs_boundary", moff.get(), 0, 0, 0)) => rep, goff, "cmvs/boundary-set-mismatch", "7.3.2"; "§ 7.3.2: a temporal unit begins a new coded video sequence with no OBU_MSDO but with the activated global layer configuration record {gid}, so it ends the coded multistream video sequence under the MSDO-alone boundary rules yet continues it under the MSDO-plus-global-LCR rules; § 7.3.2 requires the two boundary sets to be identical in a CMVS containing both an OBU_MSDO and an activated global LCR");
        }
    }

    pub(super) fn check_monotonic_order(
        &mut self,
        x: ExtendedLayerId,
        off: ByteOffset,
        rep: &mut ValidationReport,
    ) {
        let verdict = self.cmvs.monotonic_verdict();
        if matches!(verdict, MonotonicVerdict::Skip) {
            return;
        }
        let (_, g) = opt_or!(self.agreement_activation_for(x));
        let flag = g.monotonic_output_order_flag;
        let mut diffs = Vec::new();
        for other in (0..32).map(ExtendedLayerId::from_bits) {
            if other != x
                && let Some((_, og)) = self.agreement_activation_for(other)
                && og.monotonic_output_order_flag != flag
            {
                diffs.push(diag_err!(off, "sequence-state/monotonic-output-order-mismatch", "6.4.1"; "obu_xlayer_id {} activates a sequence header with monotonic_output_order_flag {} but obu_xlayer_id {} is associated with monotonic_output_order_flag {} in the same coded multistream video sequence; all extended layers must agree", x.get(), u8::from(flag), other.get(), u8::from(og.monotonic_output_order_flag)));
            }
        }
        for d in diffs {
            if matches!(verdict, MonotonicVerdict::EmitNow) {
                rep.push(d);
            } else {
                self.cmvs.queue_provisional_monotonic(d);
            }
        }
    }
}

fn ops_delay_diag(
    intra: bool,
    key: OperatingPointKey,
    prev: u64,
    sum: u64,
    off: ByteOffset,
) -> Diagnostic {
    let (sev, id, detail) = if intra {
        (
            crate::Severity::Error,
            "decoder-model/buffer-delay-sum-changed",
            "within one coded video sequence with no intervening OPS reset; § 6.10.5 requires the sum be kept constant",
        )
    } else {
        (
            crate::Severity::Warning,
            "decoder-model/buffer-delay-sum-changed-across-cvs",
            "across a coded-video-sequence or OPS-reset boundary; the § 6.4.13 / § 6.10.5 \"video sequence\" scope is unspecified, so this finding is advisory under the broad reading",
        )
    };
    Diagnostic::at(
        sev,
        id,
        "6.10.5",
        off,
        format!(
            "operating point set {} operating point {} for obu_xlayer_id {} changes its ops_decoder_buffer_delay + ops_encoder_buffer_delay sum from {prev} to {sum} {detail}",
            key.ops_id,
            key.op_index,
            key.xlayer.get()
        ),
    )
}
