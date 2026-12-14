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
pub(super) type GlobalLcrRec = (std::sync::Arc<LcrGlobalInfo>, Off, u64);
pub(super) type OpsRec = (u8, u8, Option<Off>, Vec<OpsExplicitEntry>);
pub(super) type OpsAvailabilityStore = OpsStore<OpsRec>;

#[derive(Debug, Clone, Default)]
pub(super) struct LcrDetails {
    pub(super) maps: Option<(LcrEmbeddedLayerInfo, Off)>,
    pub(super) ptl: Option<(LcrSeqProfileTierLevelInfo, Off)>,
    pub(super) rep_info: Option<(LcrRepInfo, Off)>,
}

#[derive(Debug)]
pub(super) struct LcrAssoc(
    pub(super) bool,
    pub(super) u8,
    pub(super) Option<u8>,
    pub(super) Option<GlobalLcrRec>,
    pub(super) LcrDetails,
);

fn lcr_key(x: XId, seq: SeqId, global: bool, id: u8, tag: u8) -> u64 {
    u64::from_le_bytes([x.get(), seq.get(), u8::from(global), id, tag, 0, 0, 0])
}
fn seq_tag(x: XId, seq: SeqId) -> u64 {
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
        obu: &Env<'_>,
        rec: &LayerConfigurationRecord,
        opt: &Opt,
        rep: &mut Rep,
    ) {
        let (x, off, dec) = (
            obu.header.extended_layer_id,
            obu.offset,
            !opt.has_external_hls(),
        );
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
                    *s = Some((std::sync::Arc::new(info.clone()), off, self.cvs.tu_index));
                }
                self.hls.glcr_details.retain(|(id, _), _| *id != gid);
                for p in &info.seq_ptl_infos {
                    self.hls
                        .glcr_details
                        .entry((gid, XId::from_bits(p.xlayer_id)))
                        .or_default()
                        .ptl = Some((*p, off));
                }
                for p in &info.payloads {
                    let e = self
                        .hls
                        .glcr_details
                        .entry((gid, XId::from_bits(p.xlayer_id)))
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
                    } else if dec {
                        emit_err!(rep, off, "lcr/global-lcr-unavailable", "7.3.8.3"; "local layer configuration record for obu_xlayer_id {} references lcr_global_id {}, but no global layer configuration record with that id is available in-band (external HLS is disabled)", x.get(), info.global_id);
                    }
                }
                if let Some(aid) = info.local_atlas_id {
                    if aid < 8 && (self.hls.local_atlases[usize::from(x.get())] & (1u8 << aid)) != 0
                    {
                        self.rap.note_ref(RapHlsKey::Atlas(x.get(), aid), x, off);
                    } else if dec {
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

    pub(super) fn check_seq_lcr_ref(&self, obu: &Env<'_>, id: u8, opt: &Opt, rep: &mut Rep) {
        let x = obu.header.extended_layer_id;
        if id == 0 || self.hls.llcr_parents.contains_key(&(x, id)) {
            return;
        }
        if let Some(xm) = self.hls.glcr_map(id) {
            let bit = x.get();
            check_err!(!opt.has_external_hls() && bit < 31 && xm & (1u32 << bit) == 0 => rep, obu.offset, "lcr/global-xlayer-map-missing-xlayer", "6.4.1"; "sequence header for obu_xlayer_id {bit} references global layer configuration record {id} via seq_lcr_id, but that xlayer is not set in its lcr_xlayer_map (0x{xm:08x})");
        } else {
            check_err!(!opt.has_external_hls() => rep, obu.offset, "hls/unavailable-layer-configuration-record", "7.3.8.3"; "sequence header references seq_lcr_id {id}, but no local layer configuration record in obu_xlayer_id {} and no global layer configuration record with that id is available in-band (external HLS is disabled)", x.get());
        }
    }

    fn activated_glcr_where(
        &self,
        accept: impl Fn(XId, &GlobalLcrRec) -> bool,
    ) -> Option<(u8, &GlobalLcrRec)> {
        self.confirmed_x.iter().find_map(|x| {
            let (sid, _) = self.agreement_activation_for(x)?;
            let a = self.lcr_assoc.get(&(x, sid)).filter(|a| a.0)?;
            let rec = a.3.as_ref()?;
            accept(x, rec).then_some((a.1, rec))
        })
    }

    pub(super) fn activate_glcr_ref(&mut self, x: XId, seq: SeqId) {
        self.glcr_keys_in_tu |= 1 << x.get();
        let a = self.lcr_assoc.get(&(x, seq));
        self.active_glcr_ref[usize::from(x.get())] = Some((
            self.cvs.tu_index,
            a.and_then(|a| a.2),
            a.and_then(|a| a.3.as_ref()).map(|r| r.1),
        ));
    }

    pub(super) fn resolve_glcr_group_agreement(&mut self, tu: u64, opt: &Opt, rep: &mut Rep) {
        let keys = core::mem::take(&mut self.glcr_keys_in_tu);
        let facts = opt_or!(self.cmvs.last_completed);
        if opt.has_external_hls() {
            return;
        }
        let act_g = keys != 0
            && self
                .active_glcr_ref
                .iter()
                .flatten()
                .any(|a| a.0 == tu && a.2.is_some());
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
                .filter(|a| a.0 >= start && decl.is_none_or(|m| m.0[usize::from(x)].is_some()))
                .map(|a| (x, a))
        });
        let (exp, off) = opt_or!(in_grp.clone().find_map(|(_, a)| a.1.zip(a.2)));
        let mut mis = 0;
        for (x, a) in in_grp {
            if a.1 != Some(exp) {
                let bit = 1 << x;
                mis |= bit;
                check_err!(self.glcr_mismatches & bit == 0 => rep, off, "lcr/global-reference-mismatch", "6.8.2"; "Extended layer {x} references global LCR {}. Expected global LCR {exp}.", a.1.map_or_else(|| "none".to_owned(), |id| format!("{id}")));
            }
        }
        self.glcr_mismatches = mis;
    }

    fn check_lcr_msdo_agreement(
        once: &mut ReportedChecks,
        gid: u8,
        g: &GlobalLcrRec,
        msdo: &MultistreamDecoderOperation,
        moff: Off,
        rep: &mut Rep,
    ) {
        use MsdoLcrViolation as V;
        macro_rules! agree_map {
            ($v:expr; $($p:pat => $fld:expr, $id:expr, ($($a:tt)+);)* @tail $($t:tt)*) => {
                match $v {
                    $($p => lcr_agree!(once, rep, gid, g.1, moff, $fld, $id; $($a)+),)*
                    $($t)*
                }
            };
        }
        check_msdo_global_lcr_agreement(msdo, &g.0, |v| {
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
                    if let (Some(sub), Some(ptl)) = (msdo.sub_streams().get(sub_index), g.0.seq_ptl_infos.iter().find(|p| p.xlayer_id == sx)) {
                        lcr_agree!(once, rep, gid, g.1, moff, u32::from(sx), "lcr/msdo-substream-ptl-mismatch"; "§ 6.8.2: for sub_xlayer_id {sx}, the OBU_MSDO's (sub_stream_max_profile, sub_stream_max_level, sub_stream_max_tier) = ({}, {}, {}) must equal the activated global layer configuration record {gid}'s (lcr_seq_profile_idc, lcr_max_level_idx, lcr_tier_flag) = ({}, {}, {})", sub.sub_stream_max_profile, sub.sub_stream_max_level, sub.sub_stream_max_tier, ptl.seq_profile_idc.get(), ptl.max_level_idx, u8::from(ptl.tier_flag));
                    }
                }
            }
        });
    }

    pub(super) fn snapshot_lcr_assoc(&mut self, x: XId, sid: SeqId, id: u8) {
        let assoc = if id == 0 {
            None
        } else if let Some(&p) = self.hls.llcr_parents.get(&(x, id)) {
            let det = self
                .hls
                .llcr_details
                .get(&(x, id))
                .cloned()
                .unwrap_or_default();
            Some(LcrAssoc(false, id, (p != 0).then_some(p), None, det))
        } else if self.hls.glcr_map(id).is_some() {
            let rec = self
                .glcr_recs
                .get(usize::from(id))
                .and_then(Option::as_ref)
                .cloned();
            let det = self
                .hls
                .glcr_details
                .get(&(id, x))
                .cloned()
                .unwrap_or_default();
            Some(LcrAssoc(true, id, Some(id), rec, det))
        } else {
            None
        };
        if let Some(a) = assoc {
            self.lcr_assoc.insert((x, sid), a);
        } else {
            self.lcr_assoc.remove(&(x, sid));
        }
    }

    pub(super) fn check_activated_lcr(&mut self, x: XId, opt: &Opt, rep: &mut Rep) {
        if opt.has_external_hls() {
            return;
        }
        let (sid, g) = opt_or!(self.confirmed_activation_for(x));
        let assoc = opt_or!(self.lcr_assoc.get(&(x, sid)));
        let (is_g, lid, xv, sv) = (assoc.0, assoc.1, x.get(), sid.get());
        let scope = if is_g { "global" } else { "local" };
        let (hw, hh) = (g.max_frame_width.get(), g.max_frame_height.get());
        if let Some((ref maps, off)) = assoc.4.maps {
            let (st, bk) = (seq_tag(x, sid), lcr_key(x, sid, is_g, lid, 0));
            if let Some((c, r)) = mlayer_closure_violation(maps.mlayer_map, g.mlayer_dependency_map)
            {
                check_err!(self.dep_once.entry(st).or_default().insert(("dep_lcr_m", bk, off.get(), 0)) => rep, off, "lcr/mlayer-dependency-missing", "6.8.9"; "activated {scope} layer configuration record {lid} includes embedded layer {c} but not embedded layer {r} for extended layer {xv}, which the activated sequence header {sv}'s MLayerDependencyMap[{c}][{r}] requires");
            }
            for layer in &maps.layers {
                let m = layer.mlayer_index;
                if let Some((c, r)) =
                    tlayer_closure_violation(m, layer.tlayer_map, &g.tlayer_dependency_map)
                {
                    check_err!(self.dep_once.entry(st).or_default().insert(("dep_lcr_t", bk, off.get(), u64::from(m))) => rep, off, "lcr/tlayer-dependency-missing", "6.8.9"; "activated {scope} layer configuration record {lid} includes temporal layer {c} of embedded layer {m} but not temporal layer {r} for extended layer {xv}, which the activated sequence header {sv}'s TLayerDependencyMap[{m}][{c}][{r}] requires");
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
        if let Some((ptl, off)) = assoc.4.ptl {
            ptl_checks! { self, rep, x, sid, is_g, lid, off, scope;
                0, "lcr/ptl-profile-exceeds-max", u32::from(g.seq_profile_idc.get()), u32::from(ptl.seq_profile_idc.get()), "seq_profile_idc", "lcr_seq_profile_idc";
                1, "lcr/ptl-level-exceeds-max", u32::from(g.seq_level_idx.get()), u32::from(ptl.max_level_idx), "seq_level_idx", "lcr_max_level_idx";
                2, "lcr/ptl-tier-exceeds-max", u32::from(matches!(g.seq_tier, Tier::High)), u32::from(ptl.tier_flag), "seq_tier", "lcr_tier_flag";
                3, "lcr/ptl-mlayer-count-exceeds-max", u32::from(g.seq_max_mlayer_count.get()), u32::from(ptl.max_mlayer_count), "seq_max_mlayer_cnt_minus_1 + 1", "lcr_max_mlayer_count";
            }
        }
        if let Some((ref r, off)) = assoc.4.rep_info {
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
        obu: &Env<'_>,
        ops: &OperatingPointSet,
        opt: &Opt,
        rep: &mut Rep,
    ) {
        self.check_ops_semantics(obu, ops, rep);
        check_ops_level_tier_value_space(obu, ops, rep);
        self.check_ops_delay_sums(obu, ops, opt, rep);
        let entries = ops_explicit_entries(ops);
        if !ext_declares_seq(opt) {
            for e in &entries {
                if let Some((id, g)) = self.agreement_activation_for(e.xlayer_id) {
                    Self::check_ops_entry(
                        &mut self.dep_once,
                        obu.offset,
                        ops.ops_id,
                        e,
                        id,
                        &g,
                        rep,
                    );
                }
            }
        }
        let defines = ops.ops_cnt > 0;
        self.ops.apply(
            ops.xlayer_id,
            ops.ops_id,
            ops.reset_flag,
            defines.then_some((ops.ops_id, ops.ops_cnt, Some(obu.offset), entries)),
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
        obu: &Env<'_>,
        ops: &OperatingPointSet,
        rep: &mut Rep,
    ) {
        use OpsViolation as V;
        validate_ops_semantics(
            ops,
            true,
            |id| self.ops.get(ops.xlayer_id, id).map(|r| r.1),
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
        deps: &mut ReportedDeps,
        off: Off,
        ops_id: u8,
        e: &OpsExplicitEntry,
        sid: SeqId,
        g: &SequenceHeaderGeneral,
        rep: &mut Rep,
    ) {
        let (st, ok, pi, x, sv) = (
            seq_tag(e.xlayer_id, sid),
            (u64::from(ops_id) << 32) | u64::from(e.payload_index),
            e.payload_index,
            e.xlayer_id.get(),
            sid.get(),
        );
        if let Some((c, r)) = mlayer_closure_violation(e.info.mlayer_map, g.mlayer_dependency_map) {
            check_err!(deps.entry(st).or_default().insert(("dep_ops_m", ok, off.get(), 0)) => rep, off, "ops/mlayer-dependency-missing", "6.10.7"; "OPS {ops_id} operating point {pi} for extended layer {x} includes embedded layer {c} but not embedded layer {r}, which the activated sequence header {sv}'s MLayerDependencyMap[{c}][{r}] requires");
        }
        for &(m, tmask) in &e.info.tlayer_maps {
            if let Some((c, r)) = tlayer_closure_violation(m, tmask, &g.tlayer_dependency_map) {
                check_err!(deps.entry(st).or_default().insert(("dep_ops_t", ok, off.get(), u64::from(m))) => rep, off, "ops/tlayer-dependency-missing", "6.10.7"; "OPS {ops_id} operating point {pi} for extended layer {x} includes temporal layer {c} of embedded layer {m} but not temporal layer {r}, which the activated sequence header {sv}'s TLayerDependencyMap[{m}][{c}][{r}] requires");
            }
        }
    }

    fn check_ops_delay_sums(
        &mut self,
        obu: &Env<'_>,
        ops: &OperatingPointSet,
        opt: &Opt,
        rep: &mut Rep,
    ) {
        if opt.has_external_hls() {
            return;
        }
        let scope = (
            self.cvs.gen_epoch(ops.xlayer_id),
            self.ops.effective_reset_generation(ops.xlayer_id) + u64::from(ops.reset_flag),
            self.ops
                .targeted_reset_generation(ops.xlayer_id, ops.ops_id),
        );
        let (started, tu) = (self.cvs.gen_epoch(ops.xlayer_id) > 0, self.cvs.tu_index);
        if ops.ops_cnt > 0 && !self.ops_delay.is_empty() {
            let mask = ops
                .payloads
                .iter()
                .filter(|p| p.decoder_model_info.is_some() && p.index < 32)
                .fold(0u32, |m, p| m | (1u32 << p.index));
            self.ops_delay.retain(|k, _| {
                k.0 != ops.xlayer_id
                    || k.1 != ops.ops_id
                    || (k.2 < 32 && (mask & (1u32 << k.2)) != 0)
            });
        }
        for p in &ops.payloads {
            let Some(info) = &p.decoder_model_info else {
                continue;
            };
            let (sum, key) = (
                u64::from(info.decoder_buffer_delay) + u64::from(info.encoder_buffer_delay),
                (ops.xlayer_id, ops.ops_id, p.index),
            );
            if let Some((prev, pscope, ptu)) = self.ops_delay.get(&key).copied()
                && prev != sum
            {
                if pscope == scope {
                    let diag = ops_delay_diag(true, key, prev, sum, obu.offset);
                    if started {
                        self.cvs.defer_or_emit_rep(
                            ops.xlayer_id,
                            ptu,
                            diag,
                            Some(ops_delay_diag(false, key, prev, sum, obu.offset)),
                            rep,
                        );
                    } else if ptu == tu && !ops.xlayer_id.is_global() {
                        self.cvs.pending.push((ops.xlayer_id, false, diag, None));
                    }
                } else {
                    rep.push(ops_delay_diag(false, key, prev, sum, obu.offset));
                }
            }
            self.ops_delay.insert(key, (sum, scope, tu));
        }
    }

    pub(super) fn check_seq_delay_sum(&mut self, x: XId, off: Off, opt: &Opt, rep: &mut Rep) {
        if opt.has_external_hls() {
            return;
        }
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
        if let Some((ps, pep, psid)) = self.seq_delay[xi] {
            check_warn!(pep != ep && ps != sum => rep, off, "decoder-model/buffer-delay-sum-changed-across-cvs", "6.4.13"; "the activated sequence header for extended layer {} changes its decoder_buffer_delay + encoder_buffer_delay sum from {ps} (sequence header {}) to {sum} (sequence header {}) across a coded-video-sequence boundary; the § 6.4.13 \"video sequence\" scope is unspecified, so this finding is advisory under the broad reading", x.get(), psid.get(), sid.get());
        }
        self.seq_delay[xi] = Some((sum, ep, sid));
    }

    pub(super) fn observe_brt(
        &mut self,
        obu: &Env<'_>,
        brt: &splot_core::headers::buffer_removal_timing::BufferRemovalTiming,
        opt: &Opt,
        rep: &mut Rep,
    ) {
        let (id, cnt) = opt_or!(brt.ops_reference());
        let x = obu.header.extended_layer_id;
        if let Some(&(_, rcnt, roff, _)) = self.ops.get(x, id) {
            self.rap
                .note_ref(RapHlsKey::Ops(x.get(), id), x, obu.offset);
            if cnt != rcnt {
                let def = roff.map_or_else(
                    || "supplied externally".to_owned(),
                    |o| format!("defined at byte {o}"),
                );
                emit_err!(rep, obu.offset, "brt/ops-count-mismatch", "6.11"; "OBU_BUFFER_REMOVAL_TIMING references ops_id {id} for obu_xlayer_id {} with br_ops_cnt {cnt}, but the active operating point set ({def}) has ops_cnt {rcnt}", x.get());
            }
        } else {
            check_err!(!matches!(&opt.external_hls, ExternalHlsMode::Provided(s) if s.has_operating_point_set(x.get(), id)) => rep, obu.offset, "brt/unavailable-operating-point-set", "7.3.8.5"; "OBU_BUFFER_REMOVAL_TIMING references ops_id {id} for obu_xlayer_id {}, but no operating point set with that id is available in-band or declared as external HLS", x.get());
        }
    }

    pub(super) fn complete_msdo_tu(&mut self, rep: &mut Rep) {
        self.allocs.complete_tu(self.msdo_tu_rap, rep);
        let rap = core::mem::take(&mut self.msdo_tu_rap);
        for (fp, off) in core::mem::take(&mut self.msdo_tu_fps) {
            check_err!(!rap && self.msdo_prev_fp.is_some_and(|p| p != fp) => rep, off, "msdo/non-rap-not-identical", "7.3.8.2"; "an OBU_MSDO in a temporal unit that is not a random access point (it contains no CLK / OLK / RAS OBU, § 7.4.1) differs from the previous OBU_MSDO; § 7.3.8.2 requires a non-random-access-point OBU_MSDO to be identical to the previous OBU_MSDO");
            self.msdo_prev_fp = Some(fp);
        }
    }

    pub(super) fn observe_msdo(
        &mut self,
        obu: &Env<'_>,
        msdo: Option<MultistreamDecoderOperation>,
        opt: &Opt,
        rep: &mut Rep,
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
        if !self.msdo_snaps.iter().any(|s| s.1 == obu.offset) {
            self.msdo_snaps.push((msdo, obu.offset, self.cvs.tu_index));
        }
        self.msdo_max = Some((ceilings, msdo.multistream_doh_constraint_flag, obu.offset));
        for x in self.confirmed_x.iter() {
            self.check_substream_max(x, opt, rep);
        }
    }

    pub(super) fn check_substream_max(&mut self, x: XId, opt: &Opt, rep: &mut Rep) {
        if ext_declares_seq(opt) {
            return;
        }
        let (cs, _, moff) = opt_or!(self.msdo_max.as_ref());
        let (c, moff) = (opt_or!(cs[usize::from(x.get())]), *moff);
        let (sid, g) = opt_or!(self.confirmed_activation_for(x));
        let anchor = self
            .hls
            .sequence(x, sid)
            .and_then(|s| s.offset)
            .unwrap_or(moff);
        let key = (
            "msdo_sub",
            u64::from_le_bytes([
                x.get(),
                sid.get(),
                c.max_profile,
                c.max_level,
                c.max_tier,
                0,
                0,
                0,
            ]),
            self.cvs.gen_epoch(x),
            annex_a_fp(&g),
            0,
        );
        if !self.once.insert(key) {
            return;
        }
        check_err!(g.seq_profile_idc.get() > c.max_profile => rep, anchor, "msdo/substream-profile-exceeds-max", "6.6"; "the sequence header activated for sub-stream obu_xlayer_id {} has seq_profile_idc {}, exceeding the MSDO's sub_stream_max_profile {} for that sub-stream (§ 6.6)", x.get(), g.seq_profile_idc.get(), c.max_profile);
        check_err!(g.seq_level_idx.get() > c.max_level => rep, anchor, "msdo/substream-level-exceeds-max", "6.6"; "the sequence header activated for sub-stream obu_xlayer_id {} has seq_level_idx {}, exceeding the MSDO's sub_stream_max_level {} for that sub-stream (§ 6.6)", x.get(), g.seq_level_idx.get(), c.max_level);
        let tier = u8::from(matches!(g.seq_tier, Tier::High));
        check_err!(tier > c.max_tier => rep, anchor, "msdo/substream-tier-exceeds-max", "6.6"; "the sequence header activated for sub-stream obu_xlayer_id {} has seq_tier {tier}, exceeding the MSDO's sub_stream_max_tier {} for that sub-stream (§ 6.6)", x.get(), c.max_tier);
    }

    pub(super) fn doh_flag_active(&self, before: Option<u64>) -> bool {
        let win = self.cmvs.current_cmvs_start_tu_index().or(before);
        self.msdo_max.as_ref().is_some_and(|m| m.1)
            || win.is_some_and(|s| {
                self.activated_glcr_where(|_, r| r.2 >= s)
                    .is_some_and(|(_, r)| r.0.doh_constraint_flag)
            })
    }

    pub(super) fn resolve_deferred_cmvs_checks(&mut self, opt: &Opt, rep: &mut Rep) {
        if ext_declares_seq(opt) {
            return;
        }
        if self.cmvs.committed_inside()
            && let Some(moff) = self.msdo_max.as_ref().filter(|m| !m.1).map(|m| m.2)
        {
            for x in self.confirmed_x_in_cmvs().iter() {
                if let Some((sid, g)) = self.confirmed_activation_for(x) {
                    check_err!(!g.monotonic_output_order_flag && self.once.insert(("msdo_doh", seq_tag(x, sid), self.cvs.gen_epoch(x), 0, 0)) => rep, moff, "msdo/doh-constraint-required", "6.6"; "the sequence header activated for extended layer {} has monotonic_output_order_flag == 0 inside a coded multistream video sequence, but the MSDO's multistream_doh_constraint_flag == 0; § 6.6 requires multistream_doh_constraint_flag == 1 when any activated sequence header has monotonic_output_order_flag == 0", x.get());
                }
            }
        }
        if let Some(start) = self.cmvs.current_cmvs_start_tu_index() {
            self.msdo_snaps.retain(|s| s.2 >= start);
            if let Some((gid, g)) = self
                .activated_glcr_where(|_, r| r.2 >= start)
                .map(|(id, r)| (id, r.clone()))
            {
                for (msdo, moff, _) in &self.msdo_snaps {
                    Self::check_lcr_msdo_agreement(&mut self.once, gid, &g, msdo, *moff, rep);
                }
                if !g.0.doh_constraint_flag {
                    for x in self.confirmed_x_in_cmvs().iter() {
                        if let Some((sid, sg)) = self.active_general_for(x)
                            && !sg.monotonic_output_order_flag
                        {
                            let anchor = self
                                .hls
                                .sequence(x, sid)
                                .and_then(|s| s.offset)
                                .unwrap_or(g.1);
                            let xv = x.get();
                            lcr_agree!(self.once, rep, gid, g.1, anchor, u32::from(xv), "lcr/doh-constraint-required"; "§ 6.8.2: the sequence header activated for extended layer {xv} has monotonic_output_order_flag == 0 inside a coded multistream video sequence, but the activated global layer configuration record {gid}'s lcr_doh_constraint_flag == 0; § 6.8.2 requires lcr_doh_constraint_flag == 1 when any activated sequence header has monotonic_output_order_flag == 0");
                        }
                    }
                }
            }
        }
        if self.cmvs.last_completed_is_boundary_divergence_candidate()
            && let (Some(moff), Some(btu)) = (
                self.msdo_max.as_ref().map(|m| m.2),
                self.cmvs.last_completed_tu_index(),
            )
            && let Some((gid, goff)) = self
                .activated_glcr_where(|x, _| self.confirmed_tu[usize::from(x.get())] == Some(btu))
                .map(|(id, g)| (id, g.1))
        {
            check_err!(self.once.insert(("cmvs_boundary", moff.get(), 0, 0, 0)) => rep, goff, "cmvs/boundary-set-mismatch", "7.3.2"; "§ 7.3.2: a temporal unit begins a new coded video sequence with no OBU_MSDO but with the activated global layer configuration record {gid}, so it ends the coded multistream video sequence under the MSDO-alone boundary rules yet continues it under the MSDO-plus-global-LCR rules; § 7.3.2 requires the two boundary sets to be identical in a CMVS containing both an OBU_MSDO and an activated global LCR");
        }
    }

    pub(super) fn check_monotonic_order(&mut self, x: XId, off: Off, opt: &Opt, rep: &mut Rep) {
        let verdict = self.cmvs.monotonic_verdict();
        if ext_declares_seq(opt) || matches!(verdict, MonotonicVerdict::Skip) {
            return;
        }
        let (_, g) = opt_or!(self.agreement_activation_for(x));
        let flag = g.monotonic_output_order_flag;
        let mut diffs = Vec::new();
        for (i, act) in self.active_seq.iter().enumerate() {
            let Ok(xu) = u8::try_from(i) else { continue };
            let other = XId::from_bits(xu);
            if act.is_some()
                && other != x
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
    (x, ops_id, op_idx): (XId, u8, u8),
    prev: u64,
    sum: u64,
    off: Off,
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
            "operating point set {ops_id} operating point {op_idx} for obu_xlayer_id {} changes its ops_decoder_buffer_delay + ops_encoder_buffer_delay sum from {prev} to {sum} {detail}",
            x.get()
        ),
    )
}
