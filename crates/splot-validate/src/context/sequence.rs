// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Sequence header, Annex A, and HLS availability checks.

use crate::checks::{ParsedObuPayload, ParsedSequenceHeader, run_obu_checks};
use crate::options::{ExternalHlsError, ExternalHlsObjects, ExternalSequenceHeader};
use splot_core::annexb::AnnexBObuCursor;
use splot_core::hls_state::ancillary::MfhSlotTable;

use super::*;

#[derive(Debug, Default)]
pub(super) struct DistinctMlayerTracker {
    per_x: [Option<(MLayerSet, Option<u64>, bool)>; 32],
    per_x_tu: [MLayerSet; 32],
    tu_x: XLayerSet,
}

impl DistinctMlayerTracker {
    pub(super) fn reset_cvs(&mut self, x: XId, tu: u64) {
        let i = usize::from(x.get());
        let seen = self.per_x_tu[i];
        self.per_x[i] = (!seen.is_empty()).then(|| {
            (
                seen,
                Some(tu),
                self.per_x[i].is_some_and(|s| s.2 && s.1 == Some(tu)),
            )
        });
    }
    pub(super) fn advance_tu(&mut self) {
        for x in core::mem::take(&mut self.tu_x).iter() {
            self.per_x_tu[usize::from(x.get())] = MLayerSet::default();
        }
    }
    pub(super) fn observe(&mut self, x: XId, m: MId, tu: u64) -> Option<(usize, u64)> {
        let i = usize::from(x.get());
        self.tu_x.insert(x);
        self.per_x_tu[i].insert(m);
        let st = self.per_x[i].get_or_insert_default();
        if st.2 {
            return None;
        }
        let ftu = *st.1.get_or_insert(tu);
        st.0.insert(m).then_some((st.0.len(), ftu))
    }
    pub(super) fn current(&self, x: XId) -> Option<(usize, u64)> {
        let s = self.per_x[usize::from(x.get())].as_ref()?;
        (!s.2 && !s.0.is_empty()).then_some((s.0.len(), s.1?))
    }
}

pub(super) fn ext_declares_seq(opt: &Opt) -> bool {
    matches!(&opt.external_hls, ExternalHlsMode::Provided(s) if s.declares_any_sequence_header())
}

pub(super) fn annex_a_fp(g: &SequenceHeaderGeneral) -> u64 {
    u64::from_le_bytes([
        g.seq_profile_idc.get(),
        g.chroma_format_idc.get(),
        g.bit_depth_idc.get(),
        u8::from(matches!(g.seq_tier, Tier::High)),
        g.seq_level_idx.get(),
        0,
        0,
        0,
    ])
}

pub(super) fn check_ops_level_tier_value_space(
    obu: &Env<'_>,
    ops: &OperatingPointSet,
    rep: &mut Rep,
) {
    let (off, id) = (obu.offset, ops.ops_id);
    for p in &ops.payloads {
        for e in &p.xlayer_entries {
            let Some(ptl) = e.ptl_info.as_ref() else {
                continue;
            };
            let (x, pi) = (e.xlayer_id.get(), p.index);
            check_err!(ptl.seq_profile_idc.is_reserved() => rep, off, "annex-a/profile-reserved", "A.2"; "ops_seq_profile_idc {} for extended layer {x} in OPS {id} operating point {pi} is reserved (5..=30); it conforms to no AV2 profile defined in this version of the specification", ptl.seq_profile_idc.get());
            check_err!(is_reserved_level(ptl.level_idx) => rep, off, "annex-a/level-reserved", "A.4"; "ops_level_idx {} for extended layer {x} in OPS {id} operating point {pi} is reserved (22..=30); it maps to no AV2 level defined in this version of the specification", ptl.level_idx);
            check_warn!(ptl.tier_flag && ptl.level_idx < 4 => rep, off, "annex-a/high-tier-below-4-0", "A.4"; "ops_tier_flag is High (1) with ops_level_idx {} below level 4.0 (LevelIdx 4) for extended layer {x} in OPS {id} operating point {pi}; the Table A.9 NOTE states High tier can only be signaled for level 4.0 and above (advisory: the source is an informative NOTE)", ptl.level_idx);
        }
    }
}

pub(super) fn check_seq_value_space(g: &SequenceHeaderGeneral, off: Off, rep: &mut Rep) {
    let (p, l) = (g.seq_profile_idc.get(), g.seq_level_idx.get());
    if g.seq_profile_idc.is_reserved() {
        emit_err!(rep, off, "annex-a/profile-reserved", "A.2"; "seq_profile_idc {p} is reserved (5..=30); it conforms to no AV2 profile defined in this version of the specification");
    } else {
        check_err!(!g.seq_profile_idc.allows_chroma(g.chroma_format_idc) => rep, off, "annex-a/profile-chroma-format-mismatch", "A.2"; "chroma_format_idc {} is not in the allowed set of seq_profile_idc {p}", g.chroma_format_idc.get());
    }
    check_err!(is_reserved_level(l) => rep, off, "annex-a/level-reserved", "A.4"; "seq_level_idx {l} is reserved (22..=30); it maps to no AV2 level defined in this version of the specification");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IopState {
    Single(InteroperabilityPoint),
    Mixed,
}

#[derive(Debug, Default, Clone)]
pub(super) struct IopFacts {
    pub(super) distinct_x: XLayerSet,
    pub(super) msdo: Option<(u32, Off)>,
    pub(super) msdo_prof: Option<u8>,
    pub(super) local_lcr: bool,
    pub(super) has_clk: bool,
    pub(super) iop: Option<IopState>,
    pub(super) max_emb: u32,
    pub(super) act_global_cnt: Option<u32>,
    pub(super) anchor: Option<Off>,
    pub(super) cvs_start_tu: Option<u64>,
}

#[derive(Debug, Default)]
pub(super) struct AnnexAIopTracker {
    pub(super) window: Option<IopFacts>,
    pub(super) pending: IopFacts,
}

fn max_opt(slot: &mut Option<u32>, v: u32) {
    *slot = Some(slot.unwrap_or(0).max(v));
}
fn merge_iop(a: Option<IopState>, b: Option<IopState>) -> Option<IopState> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(IopState::Single(x)), Some(IopState::Single(y))) if x == y => {
            Some(IopState::Single(x))
        }
        _ => Some(IopState::Mixed),
    }
}

macro_rules! alloc_chk {
    ($emit:expr; $($i:expr, $m:expr, $n:expr, $id:expr, $v:expr, $nv:expr, $sv:expr;)*) => {
        $($emit($i, $m, $n, $id, $v, $nv, $sv);)*
    };
}

impl ValidatorContext {
    pub(super) fn active_general_for(&self, x: XId) -> Option<(SeqId, SequenceHeaderGeneral)> {
        let id = self.active_seq[usize::from(x.get())]?;
        Some((id, self.hls.sequence_header(x, id)?.general))
    }
    pub(super) fn confirmed_x_in_cmvs(&self) -> XLayerSet {
        let start = opt_or!(self.cmvs.current_cmvs_start_tu_index() => XLayerSet::default());
        let mut out = XLayerSet::default();
        for x in self.confirmed_x.iter() {
            if self.confirmed_tu[usize::from(x.get())].is_some_and(|tu| tu >= start) {
                out.insert(x);
            }
        }
        out
    }
    pub(super) fn agreement_activation_for(
        &self,
        x: XId,
    ) -> Option<(SeqId, SequenceHeaderGeneral)> {
        let res = self.active_general_for(x)?;
        (self.confirmed_x.contains(x)
            || self
                .hls
                .layer(x)
                .is_some_and(|l| l.sequences.iter().flatten().count() == 1))
        .then_some(res)
    }
    pub(super) fn confirmed_activation_for(
        &self,
        x: XId,
    ) -> Option<(SeqId, SequenceHeaderGeneral)> {
        self.confirmed_x
            .contains(x)
            .then(|| self.active_general_for(x))
            .flatten()
    }

    pub(super) fn on_seq_activation(&mut self, x: XId, off: Off, opt: &Opt, rep: &mut Rep) {
        if let Some((sid, g)) = self.confirmed_activation_for(x)
            && let Some(soff) = self.hls.sequence(x, sid).and_then(|s| s.offset)
            && self.once.insert((
                "annex_a",
                u64::from(x.get()) | (u64::from(sid.get()) << 8),
                self.cvs.gen_epoch(x),
                annex_a_fp(&g),
                0,
            ))
        {
            check_seq_value_space(&g, soff, rep);
        }
        self.check_activated_lcr(x, opt, rep);
        if ext_declares_seq(opt) {
            return;
        }
        if let Some((id, g)) = self.agreement_activation_for(x) {
            for r in self
                .ops
                .records_for(x)
                .chain(self.ops.records_for(GLOBAL_XLAYER_ID))
            {
                for e in r.3.iter().filter(|e| e.xlayer_id == x) {
                    Self::check_ops_entry(
                        &mut self.dep_once,
                        r.2.unwrap_or(off),
                        r.0,
                        e,
                        id,
                        &g,
                        rep,
                    );
                }
            }
        }
        self.check_substream_max(x, opt, rep);
        self.note_iop_activation(x, off, opt);
    }

    pub(super) fn observe_sequence_header(
        &mut self,
        obu: &Env<'_>,
        seq: SequenceHeader,
        opt: &Opt,
        rep: &mut Rep,
    ) {
        if !sequence_header_can_activate(obu) {
            return;
        }
        let (ng, sid, x, off) = (
            seq.general,
            seq.general.seq_header_id,
            obu.header.extended_layer_id,
            obu.offset,
        );
        self.rap
            .note_resend(RapHlsKey::Seq(x, u32::from(sid.get())), x);
        self.check_seq_lcr_ref(obu, ng.seq_lcr_id.get(), opt, rep);
        self.note_seq_lcr_rap_ref(obu, ng.seq_lcr_id.get());
        let (fp, tu) = (payload_fingerprint(obu.payload), self.cvs.tu_index);
        if let Some((sfp, stu)) = self.seq_fps.insert((x, sid), (fp, tu))
            && sfp != fp
        {
            defer_err!(self.cvs, x, stu, rep, off, "hls/repeated-sequence-header-not-identical", "7.3.6"; "activated sequence header seq_header_id {} for obu_xlayer_id {} is repeated with different payload bytes", sid.get(), x.get());
        }
        let slot = &mut self.hls.layer_mut(x).sequences[usize::from(sid.get())];
        let prev = slot.as_ref().map(|e| e.header.general);
        *slot = Some(Box::new(StoredSequenceHeader {
            header: seq,
            offset: Some(off),
            fingerprint: fp,
        }));
        let xi = usize::from(x.get());
        self.active_seq[xi].get_or_insert(sid);
        self.snapshot_lcr_assoc(x, sid, ng.seq_lcr_id.get());
        if prev.is_some_and(|o| {
            o.mlayer_dependency_map != ng.mlayer_dependency_map
                || o.tlayer_dependency_map != ng.tlayer_dependency_map
                || o.seq_lcr_id != ng.seq_lcr_id
        }) {
            self.dep_once
                .remove(&(u64::from(x.get()) | (u64::from(sid.get()) << 8)));
        }
        if self.active_seq[xi] == Some(sid) {
            self.on_seq_activation(x, off, opt, rep);
            self.check_monotonic_order(x, off, opt, rep);
            if !ext_declares_seq(opt) {
                self.retro_distinct_m(x, off.saturating_add(1), rep);
            }
        }
    }

    pub(super) fn validate_active_sequence_limits(&self, obu: &Env<'_>, opt: &Opt, rep: &mut Rep) {
        if !requires_active_sequence(obu) || ext_declares_seq(opt) {
            return;
        }
        let (x, off) = (obu.header.extended_layer_id, obu.offset);
        let xi = usize::from(x.get());
        let Some(sid) = self.active_seq[xi] else {
            emit_err!(rep, off, "sequence-state/no-active-sequence-header", "7.3.8"; "{} uses obu_xlayer_id {} before an active sequence header is available", obu.header.obu_type.spec_name(), x.get());
            return;
        };
        let Some(seq) = self.hls.sequence_header(x, sid) else {
            emit_err!(rep, off, "sequence-state/unknown-sequence-header-id", "7.3.8"; "active seq_header_id {} for obu_xlayer_id {} is unavailable", sid.get(), x.get());
            return;
        };
        let (max_t, max_m) = self.confirmed_limits[xi]
            .unwrap_or((seq.general.max_tlayer_id, seq.general.max_mlayer_id));
        check_bit!(obu.header.temporal_layer_id > max_t => rep, off, BitOffset::from_bits(6), "sequence-state/tlayer-exceeds-max", "6.2.2"; "obu_tlayer_id {} exceeds active sequence max_tlayer_id {}", obu.header.temporal_layer_id.get(), max_t.get());
        check_bit!(obu.header.embedded_layer_id > max_m => rep, off.saturating_add(1), BitOffset::from_bits(0), "sequence-state/mlayer-exceeds-max", "6.2.2"; "obu_mlayer_id {} exceeds active sequence max_mlayer_id {}", obu.header.embedded_layer_id.get(), max_m.get());
    }

    pub(super) fn count_distinct_mlayer(&mut self, obu: &Env<'_>, opt: &Opt, rep: &mut Rep) {
        let x = obu.header.extended_layer_id;
        if !x.is_global()
            && !ext_declares_seq(opt)
            && let Some((cnt, ftu)) =
                self.dist_m
                    .observe(x, obu.header.embedded_layer_id, self.cvs.tu_index)
        {
            self.emit_distinct_m(x, cnt, ftu, obu.offset.saturating_add(1), rep);
        }
    }
    pub(super) fn retro_distinct_m(&mut self, x: XId, off: Off, rep: &mut Rep) {
        if let Some((cnt, ftu)) = self.dist_m.current(x) {
            self.emit_distinct_m(x, cnt, ftu, off, rep);
        }
    }
    fn emit_distinct_m(&mut self, x: XId, cnt: usize, ftu: u64, off: Off, rep: &mut Rep) {
        let (sid, g) = opt_or!(self.active_general_for(x));
        let max = usize::from(g.seq_max_mlayer_count.get());
        if cnt <= max {
            return;
        }
        let d = Diagnostic::err_bit(
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
            "6.4.1",
            off,
            BitOffset::from_bits(0),
            format_args!(
                "the coded video sequence for obu_xlayer_id {} carries {cnt} distinct obu_mlayer_id values, exceeding SeqMaxMlayerCnt {max} of the active sequence header {}",
                x.get(),
                sid.get()
            ),
        );
        self.cvs.defer_or_emit(x, ftu, d, rep);
        self.dist_m.per_x[usize::from(x.get())]
            .get_or_insert_default()
            .2 = true;
    }

    pub(super) fn note_iop_activation(&mut self, x: XId, off: Off, opt: &Opt) {
        if opt.has_external_hls() {
            return;
        }
        let (sid, g) = opt_or!(self.confirmed_activation_for(x));
        let anchor = self
            .hls
            .sequence(x, sid)
            .and_then(|s| s.offset)
            .unwrap_or(off);
        let gcnt = self
            .lcr_assoc
            .get(&(x, sid))
            .filter(|a| a.0)
            .and_then(|a| a.3.as_ref())
            .map(|r| (r.0.xlayer_map & 0x7FFF_FFFF).count_ones());
        let p = &mut self.iop.pending;
        p.max_emb = p.max_emb.max(u32::from(g.seq_max_mlayer_count.get()));
        p.anchor = Some(anchor);
        if let Some(c) = gcnt {
            max_opt(&mut p.act_global_cnt, c);
        }
        if let Some(iop) = interoperability_point(g.seq_profile_idc.get()) {
            p.iop = merge_iop(p.iop, Some(IopState::Single(iop)));
        }
    }

    pub(super) fn commit_iop_pending(&mut self, tu: u64, eos: bool, opt: &Opt, rep: &mut Rep) {
        let flush = self.iop.pending.has_clk
            && self
                .iop
                .window
                .as_ref()
                .and_then(|w| w.cvs_start_tu)
                .is_some_and(|s| s != tu);
        if flush
            && let Some(w) = self.iop.window.take()
            && !opt.has_external_hls()
        {
            Self::eval_iop(&w, rep);
        }
        let p = core::mem::take(&mut self.iop.pending);
        let w = self.iop.window.get_or_insert_default();
        w.distinct_x.union_with(p.distinct_x);
        if let Some((n, off)) = p.msdo {
            (w.msdo, w.anchor) = (
                Some((w.msdo.map_or(n, |(old, _)| old.max(n)), off)),
                Some(off),
            );
        }
        w.msdo_prof = p.msdo_prof.or(w.msdo_prof);
        w.local_lcr |= p.local_lcr;
        if let Some(c) = p.act_global_cnt {
            max_opt(&mut w.act_global_cnt, c);
        }
        w.max_emb = w.max_emb.max(p.max_emb);
        w.anchor = p.anchor.or(w.anchor);
        w.iop = merge_iop(w.iop, p.iop);
        if p.has_clk {
            w.cvs_start_tu.get_or_insert(tu);
        }
        if eos
            && let Some(w) = self.iop.window.take()
            && !opt.has_external_hls()
        {
            Self::eval_iop(&w, rep);
        }
    }

    fn eval_iop(w: &IopFacts, rep: &mut Rep) {
        use InteroperabilityPoint as I;
        let iop = opt_or!(w.msdo_prof.map_or_else(
            || match w.iop {
                Some(IopState::Single(i)) => Some(i),
                _ => None,
            },
            interoperability_point
        ));
        let ext = w
            .msdo
            .map(|(n, _)| n)
            .or(w.act_global_cnt)
            .unwrap_or_else(|| (w.distinct_x.len() as u32).max(1));
        let (emb, off, glcr) = (
            w.max_emb.max(1),
            w.anchor.unwrap_or(Off::new(0)),
            w.act_global_cnt.is_some(),
        );
        let (e, m) = (ext > 1, emb > 1);
        let (max_e, max_m, combo) = match iop {
            InteroperabilityPoint::Iop0 => (4, 1, false),
            InteroperabilityPoint::Iop1 => (4, 2, false),
            InteroperabilityPoint::Iop2 => (4, 3, true),
        };
        let mut vs = Vec::new();
        if ext > max_e {
            vs.push(format!("{ext} extended layers exceed the maximum {max_e}"));
        }
        if emb > max_m {
            vs.push(format!("{emb} embedded layers exceed the maximum {max_m}"));
        }
        if e && m && !combo {
            vs.push("more than one extended layer and more than one embedded layer (the Extended-and-Embedded combination is not permitted)".to_owned());
        }
        check_err!(!vs.is_empty() => rep, off, "annex-a/layer-budget-exceeds-iop", "A.2"; "Annex A Table A.3: interoperability point {} layer budget exceeded: {}", iop.value(), vs.join("; "));
        match_err! { (iop, e, m) => rep, off;
            (I::Iop0 | I::Iop1, true, _) if (!m || matches!(iop, I::Iop0)) && w.msdo.is_none() => "annex-a/msdo-required-for-iop", "A.2", ("Annex A Table A.4: the coded video sequence has more than one extended layer ({ext}) but contains no OBU_MSDO, which the activated profile's interoperability point requires");
            (I::Iop1, false, true) if !w.local_lcr => "annex-a/lcr-required-for-iop", "A.2", ("Annex A Table A.4: interoperability point 1 with more than one embedded layer requires a local OBU_LAYER_CONFIGURATION_RECORD, but none is present in the coded video sequence");
            (I::Iop2, true, false) if w.msdo.is_none() && !glcr => "annex-a/msdo-required-for-iop", "A.2", ("Annex A Table A.4: interoperability point 2 with more than one extended layer ({ext}) requires an OBU_MSDO or an activated global OBU_LAYER_CONFIGURATION_RECORD, but neither is present in the coded video sequence");
            (I::Iop2, false, true) if !glcr && !w.local_lcr => "annex-a/lcr-required-for-iop", "A.2", ("Annex A Table A.4: interoperability point 2 with more than one embedded layer requires a local or activated global OBU_LAYER_CONFIGURATION_RECORD, but none is present in the coded video sequence");
            (I::Iop2, true, true) if !((w.msdo.is_some() && w.local_lcr) || glcr) => "annex-a/lcr-required-for-iop", "A.2", ("Annex A Table A.4: interoperability point 2 with more than one extended layer and more than one embedded layer requires either an OBU_MSDO plus a local OBU_LAYER_CONFIGURATION_RECORD, or an activated global OBU_LAYER_CONFIGURATION_RECORD, but neither combination is present in the coded video sequence");
            _;
        }
    }

    pub(super) fn observe_mfh(
        &mut self,
        obu: &Env<'_>,
        mfh: &splot_core::hls::MultiFrameHeader,
        tail_ok: bool,
        opt: &Opt,
        rep: &mut Rep,
    ) {
        if !mfh.seq_header_id_in_range() {
            return;
        }
        let id = mfh.mfh_seq_header_id;
        let res = self.hls.resolve_sequence_header(id, obu, opt, rep);
        let x = obu.header.extended_layer_id;
        if tail_ok && let Some(mid) = self.hls.layer_mut(x).mfh.save_from_obu(obu, mfh) {
            self.rap.note_resend(RapHlsKey::Mfh(x, mid.get()), x);
            if res.is_some() {
                self.rap.note_ref(RapHlsKey::Seq(x, id), x, obu.offset);
            }
        }
    }

    pub(super) fn observe_atlas(&mut self, obu: &Env<'_>, aid: u8) {
        let x = obu.header.extended_layer_id;
        if !x.is_global() {
            if aid < 8 {
                self.hls.local_atlases[usize::from(x.get())] |= 1u8 << aid;
            }
            self.rap.note_resend(RapHlsKey::Atlas(x.get(), aid), x);
        }
    }

    pub(crate) fn with_options(opt: &Opt) -> Self {
        let mut ctx = Self::default();
        if let ExternalHlsMode::Objects(objs) = &opt.external_hls {
            ctx.hls.load_sequences(objs);
            for ops in objs.operating_points.values() {
                ctx.ops.apply(
                    ops.xlayer_id,
                    ops.ops_id,
                    false,
                    Some((ops.ops_id, ops.ops_cnt, None, ops_explicit_entries(ops))),
                );
            }
        }
        ctx
    }
}

#[derive(Debug, Default)]
pub(super) struct FrameAllocations {
    pub(super) latest: Option<MultistreamDecoderOperation>,
    multistream: bool,
    pub(super) saw_msdo: bool,
    seen: [u8; 32],
    pending: Vec<Diagnostic>,
}

impl FrameAllocations {
    pub(super) fn complete_tu(&mut self, is_rap: bool, rep: &mut Rep) {
        if is_rap {
            self.multistream = self.saw_msdo;
        }
        self.saw_msdo = false;
        if !self.pending.is_empty() {
            if self.multistream {
                rep.diagnostics.append(&mut self.pending);
            } else {
                self.pending.clear();
            }
            self.seen.fill(0);
        }
    }

    pub(super) fn check_frame(
        &mut self,
        frame: Option<&FrameHeaderCore>,
        seq: &SequenceHeader,
        obu: &Env<'_>,
        rep: &mut Rep,
    ) {
        let (size, level) = (
            frame.and_then(|f| f.frame_size),
            seq.general.seq_level_idx.get(),
        );
        let nat = opt_or!(level_limits(level));
        let (x, has_msdo) = (obu.header.extended_layer_id, self.latest.is_some());
        let alloc = self
            .latest
            .as_ref()
            .and_then(|m| m.frame_level_limits(level, x))
            .unwrap_or(nat);
        if let Some(s) = size {
            check_err!(s.width < MIN_FRAME_DIMENSION || s.height < MIN_FRAME_DIMENSION => rep, obu.offset, "annex-a/frame-size-below-minimum", "A.4"; "FrameWidth {} / FrameHeight {} must both be at least {MIN_FRAME_DIMENSION} for seq_level_idx {level}", s.width, s.height);
        }
        let mut emit = |idx: u8,
                        metric: &str,
                        name: &str,
                        rule: &'static str,
                        val: u64,
                        native: u64,
                        scaled: u64| {
            if val <= scaled {
                return;
            }
            let (out, bound, src) = if val > native {
                (&mut rep.diagnostics, native, "sequence level")
            } else {
                let s = &mut self.seen[usize::from(x.get())];
                if *s & (1 << idx) != 0 {
                    return;
                }
                *s |= 1 << idx;
                (&mut self.pending, scaled, "MSDO allocation")
            };
            out.push(diag_err!(obu.offset, rule, "A.4"; "{metric} {val} exceeds {name} {bound} under the {src} for extended layer {} (seq_level_idx {level})", x.get()));
        };
        if let Some(s) = size {
            let (w, h) = (u64::from(s.width), u64::from(s.height));
            alloc_chk! { emit;
                0, "FrameWidth", "MaxHSize", "annex-a/frame-size-exceeds-level", w, u64::from(nat.max_width), u64::from(alloc.max_width);
                1, "FrameHeight", "MaxVSize", "annex-a/frame-size-exceeds-level", h, u64::from(nat.max_height), u64::from(alloc.max_height);
                2, "FrameWidth * FrameHeight", "MaxPicSize", "annex-a/frame-size-exceeds-level", w * h, nat.max_pic_size, alloc.max_pic_size;
            }
        }
        if let Some(t) = frame.and_then(|c| c.tile_info.as_ref()) {
            let cols = u64::from(t.tile_cols);
            alloc_chk! { emit;
                3, "NumTiles", "MaxTiles", "annex-a/tile-count-exceeds-level", cols * u64::from(t.tile_rows), u64::from(nat.max_tiles), u64::from(alloc.max_tiles);
                4, "TileCols", "MaxTileCols", "annex-a/tile-count-exceeds-level", cols, u64::from(nat.max_tile_cols), u64::from(alloc.max_tile_cols);
            }
        }
        let nrefs = nat.excess_ref_frames(seq, frame);
        let arefs = if has_msdo {
            alloc.excess_ref_frames(seq, frame)
        } else {
            nrefs
        };
        if let Some((cnt, _)) = nrefs.or(arefs) {
            alloc_chk! { emit; 5, "NumRefFrames", "MaxLevelRefFrames", "annex-a/reference-count-exceeds-level", u64::from(cnt), u64::from(nrefs.map_or(cnt, |(_, m)| m)), u64::from(arefs.map_or(cnt, |(_, m)| m)); }
        }
    }
}

#[derive(Debug)]
pub(super) struct StoredSequenceHeader {
    pub(super) header: SequenceHeader,
    pub(super) offset: Option<Off>,
    pub(super) fingerprint: u64,
}

#[derive(Debug, Default)]
pub(super) struct LayerHls {
    pub(super) sequences: [Option<Box<StoredSequenceHeader>>; MAX_SEQ_NUM as usize],
    pub(super) mfh: MfhSlotTable,
    pub(super) qm: QuantizerMatrixState,
    pub(super) fg_updated: u8,
    pub(super) fg_avail: [Option<FgmSlot>; MAX_FILM_GRAIN],
}

#[derive(Debug, Default)]
pub(super) struct HlsAvailabilityStore {
    pub(super) layers: [Option<Box<LayerHls>>; GLOBAL_XLAYER_ID.get() as usize + 1],
    pub(super) glcr_maps: [Option<u32>; 8],
    pub(super) llcr_parents: BTreeMap<(XId, u8), u8>,
    pub(super) glcr_details: BTreeMap<(u8, XId), LcrDetails>,
    pub(super) llcr_details: BTreeMap<(XId, u8), LcrDetails>,
    pub(super) local_atlases: [u8; 32],
}

impl HlsAvailabilityStore {
    pub(super) fn layer(&self, x: XId) -> Option<&LayerHls> {
        self.layers[usize::from(x.get())].as_deref()
    }
    pub(super) fn layer_mut(&mut self, x: XId) -> &mut LayerHls {
        self.layers[usize::from(x.get())].get_or_insert_default()
    }
    pub(super) fn sequence(&self, x: XId, id: SeqId) -> Option<&StoredSequenceHeader> {
        self.layer(x)?.sequences[usize::from(id.get())].as_deref()
    }
    pub(super) fn sequence_header(&self, x: XId, id: SeqId) -> Option<&SequenceHeader> {
        self.sequence(x, id).map(|s| &s.header)
    }
    pub(super) fn glcr_map(&self, id: u8) -> Option<u32> {
        self.glcr_maps.get(usize::from(id)).copied().flatten()
    }
    pub(super) fn mfh(&self, x: XId, id: MfhId) -> Option<&MultiFrameHeaderRecord> {
        self.layer(x)?.mfh.get(id)
    }
    pub(super) fn resolve_sequence_header(
        &self,
        id: u32,
        obu: &Env<'_>,
        opt: &Opt,
        rep: &mut Rep,
    ) -> Option<SeqId> {
        if let Some(sid) = SeqId::try_new(id)
            && self.sequence(obu.header.extended_layer_id, sid).is_some()
        {
            return Some(sid);
        }
        if let ExternalHlsMode::Provided(set) = &opt.external_hls
            && set.has_sequence_header(id)
        {
            return None;
        }
        let dis = matches!(opt.external_hls, ExternalHlsMode::Disabled);
        let note = if dis {
            " (external HLS is disabled)"
        } else {
            " in-band or through the supplied external HLS"
        };
        if obu.header.obu_type == ObuType::MultiFrameHeader {
            emit_err!(rep, obu.offset, "mfh/sequence-header-unavailable", "7.3.8.6"; "multi-frame header references mfh_seq_header_id {id}, but no sequence header with that id is available{note}");
        } else {
            emit_err!(rep, obu.offset, "hls/unavailable-sequence-header", "7.3.8.6"; "frame header references sequence header {id}, but no sequence header with that id is available{note}");
        }
        check_warn!(dis => rep, obu.offset, "hls/external-hls-disabled", "7.3.8.1"; "sequence header {id} is not available in-band and external HLS is disabled; supply it via ValidationOptions if it is provided through external means");
        None
    }
    pub(super) fn load_sequences(&mut self, objs: &ExternalHlsObjects) {
        for (&(x, id), h) in &objs.sequences {
            self.layer_mut(x).sequences[usize::from(id.get())] =
                Some(Box::new(StoredSequenceHeader {
                    header: h.header.as_ref().clone(),
                    offset: None,
                    fingerprint: h.fingerprint,
                }));
        }
    }
}

pub(crate) fn parse_external_hls(bytes: &[u8]) -> Result<ExternalHlsObjects, ExternalHlsError> {
    use ParsedObuPayload as P;
    if bytes.is_empty() {
        return Err(ExternalHlsError::Empty);
    }
    let (mut sequences, mut operating_points) = (BTreeMap::new(), BTreeMap::new());
    let (mut cursor, ctx) = (
        AnnexBObuCursor::new(bytes, Off::new(0)),
        ValidatorContext::default(),
    );
    let check_rep = |r: Rep| {
        r.diagnostics
            .into_iter()
            .find(|d| d.severity == crate::Severity::Error)
            .map_or(Ok(()), |e| {
                Err(ExternalHlsError::InvalidObject(Box::new(e)))
            })
    };
    while let Some(obu) = cursor.next_obu()? {
        let (off, x) = (obu.offset, obu.header.extended_layer_id);
        let unsup = |reason| {
            Err(ExternalHlsError::Unsupported {
                offset: off,
                reason,
            })
        };
        if !matches!(
            obu.header.obu_type,
            ObuType::SequenceHeader | ObuType::OperatingPointSet
        ) {
            return unsup("Supply only sequence headers and operating point sets.");
        }
        let (mut rep, parsed) = (Rep::new(), ParsedObuPayload::parse(&obu));
        run_obu_checks(&obu, &parsed, &mut rep);
        match parsed {
            P::SequenceHeader(Ok(ParsedSequenceHeader {
                header: Some(seq),
                tail: Some(Ok(())),
                ..
            })) => {
                if seq.general.seq_lcr_id.get() != 0 {
                    return unsup("The sequence header requires a layer configuration record.");
                }
                check_seq_value_space(&seq.general, off, &mut rep);
                check_rep(rep)?;
                let sid = seq.general.seq_header_id;
                let entry = ExternalSequenceHeader {
                    header: seq,
                    fingerprint: payload_fingerprint(obu.payload),
                };
                if sequences.insert((x, sid), entry).is_some() {
                    return Err(ExternalHlsError::Duplicate { offset: off });
                }
            }
            P::OperatingPointSet(Ok((ops, Ok(())))) => {
                if ops.reset_flag || ops.ops_cnt == 0 {
                    return unsup("Supply a definition without an operating point set reset.");
                }
                if ops.payloads.iter().any(|p| {
                    p.xlayer_entries
                        .iter()
                        .any(|e| matches!(e.mlayer, OpsMlayerSource::Inherited { .. }))
                }) {
                    return unsup("Supply operating points without inherited layer configuration.");
                }
                ctx.check_ops_semantics(&obu, &ops, &mut rep);
                check_ops_level_tier_value_space(&obu, &ops, &mut rep);
                check_rep(rep)?;
                if operating_points.insert((x, ops.ops_id), ops).is_some() {
                    return Err(ExternalHlsError::Duplicate { offset: off });
                }
            }
            P::SequenceHeader(
                Ok(ParsedSequenceHeader {
                    tail: Some(Err(e)), ..
                })
                | Err(e),
            )
            | P::OperatingPointSet(Ok((_, Err(e))) | Err(e)) => return Err(e.into()),
            _ => return unsup("Splot cannot parse the full OBU payload."),
        }
    }
    Ok(ExternalHlsObjects {
        sequences,
        operating_points,
    })
}
