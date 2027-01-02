// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Temporal-unit ordering, CVS boundaries, and RAP replay checks.

use std::collections::{BTreeMap, BTreeSet};

use super::*;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum TuPhase {
    #[default]
    Awaiting,
    Global,
    Coded,
}

#[derive(Debug, Default)]
pub(super) struct TemporalUnitState {
    phase: TuPhase,
    cur_x: Option<ExtendedLayerId>,
    rep_missing: bool,
    saw_obu: bool,
    delim_off: Option<ByteOffset>,
    saw_suf: bool,
    frame_started: XLayerSet,
}

impl TemporalUnitState {
    pub(super) fn observe_obu(&mut self, obu: &ObuEnvelope<'_>, rep: &mut ValidationReport) {
        let (ty, x, off) = (
            obu.header.obu_type,
            obu.header.extended_layer_id,
            obu.offset,
        );
        if ty.is_reserved() {
            return;
        }
        if ty == ObuType::TemporalDelimiter {
            if x.is_global() {
                if self.phase != TuPhase::Awaiting && !self.saw_obu {
                    emit_err!(rep, off, "obu-order/duplicate-temporal-delimiter", "7.3.7"; "a temporal unit must start with exactly one global OBU_TEMPORAL_DELIMITER; found a second delimiter with no intervening OBU");
                } else {
                    self.finish(rep);
                }
                *self = Self {
                    phase: TuPhase::Global,
                    delim_off: Some(off),
                    ..Self::default()
                };
            } else if self.phase == TuPhase::Awaiting {
                self.missing_delim_once(obu, rep);
            }
            return;
        }
        if self.phase == TuPhase::Awaiting {
            self.missing_delim_once(obu, rep);
        }
        self.saw_obu = true;
        match ty {
            ObuType::Padding => {
                check_err!(!(x.is_global() || self.phase == TuPhase::Coded && self.cur_x == Some(x)) => rep, off, "obu-order/padding-non-global-outside-coded-layer", "7.3.7"; "OBU_PADDING outside a coded extended layer unit must use obu_xlayer_id == GLOBAL_XLAYER_ID, found {}", x.get());
            }
            ObuType::MetadataShort | ObuType::MetadataGroup if x.is_global() => {
                match metadata_is_suffix(obu) {
                    Some(false) => self.observe_global_prefix(obu, rep),
                    Some(true) => self.saw_suf = true,
                    None => {}
                }
            }
            ObuType::Msdo
            | ObuType::LayerConfigurationRecord
            | ObuType::OperatingPointSet
            | ObuType::AtlasSegment
                if x.is_global() =>
            {
                self.observe_global_prefix(obu, rep);
            }
            _ if !x.is_global() => self.observe_coded(obu, rep),
            _ => {}
        }
    }

    pub(super) fn finish(&self, rep: &mut ValidationReport) {
        if let (TuPhase::Global, Some(off)) = (self.phase, self.delim_off) {
            emit_err!(rep, off, "obu-order/temporal-unit-without-coded-layer", "7.3.1"; "a temporal unit must contain at least one coded output frame unit; this one ends without a coded extended layer unit (the stream may be truncated)");
        }
    }

    fn missing_delim_once(&mut self, obu: &ObuEnvelope<'_>, rep: &mut ValidationReport) {
        if !core::mem::replace(&mut self.rep_missing, true) {
            emit_err!(rep, obu.offset, "obu-order/temporal-unit-missing-delimiter", "7.3.7"; "{} appears before a global OBU_TEMPORAL_DELIMITER starts the temporal unit", obu.header.obu_type.spec_name());
        }
    }

    fn observe_global_prefix(&self, obu: &ObuEnvelope<'_>, rep: &mut ValidationReport) {
        let name = obu.header.obu_type.spec_name();
        if self.saw_suf {
            emit_err!(rep, obu.offset, "obu-order/global-hls-after-metadata-suffix", "7.3.7"; "{name} with GLOBAL_XLAYER_ID appears after a global suffix metadata OBU (metadata_is_suffix == 1); the global HLS prefix region must precede the coded extended layer units and their suffix metadata");
        } else if self.phase == TuPhase::Coded {
            emit_err!(rep, obu.offset, "obu-order/global-hls-after-coded-layer", "7.3.7"; "{name} with GLOBAL_XLAYER_ID appears after a coded extended layer unit");
        }
    }

    fn observe_coded(&mut self, obu: &ObuEnvelope<'_>, rep: &mut ValidationReport) {
        let (x, ty, off) = (
            obu.header.extended_layer_id,
            obu.header.obu_type,
            obu.offset,
        );
        match self.cur_x {
            Some(cur) if x < cur => {
                emit_err!(rep, off, "obu-order/xlayer-order-not-ascending", "7.3.7"; "coded extended layer units must appear in ascending obu_xlayer_id order within a temporal unit (found {} after {})", x.get(), cur.get());
            }
            Some(cur) if x == cur => {}
            _ => self.cur_x = Some(x),
        }
        self.phase = TuPhase::Coded;
        if matches!(
            ty,
            ObuType::LayerConfigurationRecord
                | ObuType::OperatingPointSet
                | ObuType::AtlasSegment
                | ObuType::SequenceHeader
        ) {
            check_err!(self.frame_started.contains(x) => rep, off, "obu-order/non-global-hls-before-coded-layer", "7.3.6"; "{} for obu_xlayer_id {} appears after the coded frame region of its coded extended layer unit has begun; the HLS header OBUs (LCR / OPS / atlas / sequence header) must precede the coded frame units", ty.spec_name(), x.get());
        } else {
            self.frame_started.insert(x);
        }
    }
}

pub(super) fn requires_active_sequence(obu: &ObuEnvelope<'_>) -> bool {
    !obu.header.extended_layer_id.is_global()
        && !matches!(
            obu.header.obu_type,
            ObuType::Reserved0
                | ObuType::Reserved(_)
                | ObuType::SequenceHeader
                | ObuType::TemporalDelimiter
                | ObuType::LayerConfigurationRecord
                | ObuType::OperatingPointSet
                | ObuType::AtlasSegment
        )
}
pub(super) fn metadata_is_suffix(obu: &ObuEnvelope<'_>) -> Option<bool> {
    obu.payload.first().map(|&b| (b & 0x80) != 0)
}

/// A finding that waits for the end of the temporal unit.
#[derive(Debug)]
struct Deferred {
    layer: ExtendedLayerId,
    /// The finding applies only when the layer starts no CVS in the temporal unit.
    cvs_scoped: bool,
    finding: Diagnostic,
    on_drop: Option<Diagnostic>,
    omitted: usize,
}

impl Deferred {
    fn settle(self, started: bool, rep: &mut ValidationReport) {
        let finding = if self.cvs_scoped == started {
            self.on_drop
        } else {
            Some(self.finding)
        };
        if let Some(finding) = finding {
            push_with_omitted(finding, self.omitted, rep);
        }
    }
}

fn push_with_omitted(mut finding: Diagnostic, omitted: usize, rep: &mut ValidationReport) {
    if omitted > 0 {
        finding.message = format!(
            "{} (and {omitted} more violations of this rule)",
            finding.message
        );
    }
    rep.push(finding);
}

/// The violations that one OBU causes with earlier ones. Each layer and rule has one finding, with
/// the first violation and the number of the others.
#[derive(Debug, Default)]
pub(super) struct Conflicts(BTreeMap<(ExtendedLayerId, bool, &'static str), (Diagnostic, usize)>);

impl Conflicts {
    pub(super) fn add(
        &mut self,
        layer: ExtendedLayerId,
        same_tu: bool,
        rule: &'static str,
        finding: impl FnOnce(&'static str) -> Diagnostic,
    ) {
        self.0
            .entry((layer, same_tu, rule))
            .and_modify(|(_, omitted)| *omitted += 1)
            .or_insert_with(|| (finding(rule), 0));
    }

    pub(super) fn report(self, cvs: &mut CvsTracker, rep: &mut ValidationReport) {
        for ((layer, same_tu, _), (finding, omitted)) in self.0 {
            if same_tu {
                push_with_omitted(finding, omitted, rep);
            } else {
                cvs.defer(layer, true, finding, None, omitted);
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct CvsTracker {
    pub(super) tu_index: u64,
    pub(super) started_tu: [Option<u64>; 32],
    gen_cnt: u64,
    gen_for: [u64; 32],
    pending: Vec<Deferred>,
}

impl CvsTracker {
    pub(super) fn start_cvs(&mut self, x: ExtendedLayerId, rep: &mut ValidationReport) {
        let i = usize::from(x.get());
        if self.started_tu[i] != Some(self.tu_index) {
            self.gen_cnt += 1;
            self.gen_for[i] = self.gen_cnt;
        }
        self.started_tu[i] = Some(self.tu_index);
        for deferred in self.pending.extract_if(.., |e| e.layer == x) {
            deferred.settle(true, rep);
        }
    }
    pub(super) fn gen_epoch(&self, x: ExtendedLayerId) -> u64 {
        if x.is_global() {
            self.gen_cnt
        } else {
            self.gen_for[usize::from(x.get())]
        }
    }
    pub(super) fn defer_or_emit(
        &mut self,
        x: ExtendedLayerId,
        rec_tu: u64,
        d: Diagnostic,
        rep: &mut ValidationReport,
    ) {
        self.defer_or_emit_rep(x, rec_tu, d, None, rep);
    }
    pub(super) fn defer_or_emit_rep(
        &mut self,
        x: ExtendedLayerId,
        rec_tu: u64,
        d: Diagnostic,
        on_drop: Option<Diagnostic>,
        rep: &mut ValidationReport,
    ) {
        if rec_tu == self.tu_index {
            rep.push(d);
        } else {
            self.defer(x, true, d, on_drop, 0);
        }
    }
    /// Keeps a finding until the end of the temporal unit. After [`HISTORY_LIMIT`] ones, it only
    /// counts the findings with the same layer and rule as a later one.
    pub(super) fn defer(
        &mut self,
        layer: ExtendedLayerId,
        cvs_scoped: bool,
        finding: Diagnostic,
        on_drop: Option<Diagnostic>,
        omitted: usize,
    ) {
        let known = self.pending.iter_mut().skip(HISTORY_LIMIT).find(|e| {
            (e.layer, e.cvs_scoped) == (layer, cvs_scoped) && e.finding.rule_id == finding.rule_id
        });
        if let Some(known) = known {
            known.omitted += omitted + 1;
            return;
        }
        self.pending.push(Deferred {
            layer,
            cvs_scoped,
            finding,
            on_drop,
            omitted,
        });
    }
    pub(super) fn flush(&mut self, rep: &mut ValidationReport) {
        if self.pending.is_empty() {
            return;
        }
        let (tu, any) = (
            self.tu_index,
            self.started_tu.contains(&Some(self.tu_index)),
        );
        for deferred in core::mem::take(&mut self.pending) {
            let started = if deferred.layer.is_global() {
                any
            } else {
                self.started_tu[usize::from(deferred.layer.get())] == Some(tu)
            };
            deferred.settle(started, rep);
        }
    }
    pub(super) fn drop_rules(&mut self, x: ExtendedLayerId, ids: &[&str]) {
        self.pending.retain(|e| {
            !((e.layer == x || e.layer.is_global()) && ids.contains(&e.finding.rule_id.as_str()))
        });
    }
}

impl ValidatorContext {
    pub(super) fn complete_tu(
        &mut self,
        eos: bool,
        structure: &[StructureFact],
        opt: &ValidationOptions,
        rep: &mut ValidationReport,
    ) {
        let done = self.cvs.tu_index;
        if eos {
            self.tu.finish(rep);
        }
        self.cvs.flush(rep);
        if !eos {
            self.cvs.tu_index += 1;
            self.tc_pend.clear();
        }
        let cmvs_win = self.cmvs.current_cmvs_start_tu_index();
        self.cmvs.complete_temporal_unit(done, |d| rep.push(d));
        self.resolve_deferred_cmvs_checks(rep);
        self.resolve_glcr_group_agreement(done, rep);
        self.commit_iop_pending(done, eos, rep);
        self.complete_msdo_tu(rep);
        self.rap.complete_tu(done, opt, rep);
        if eos {
            for x in 0u8..32 {
                if !self.scan_scopes[usize::from(x)].is_empty() {
                    self.flush_scan_scope(ExtendedLayerId::from_bits(x), u64::MAX, rep);
                }
            }
            self.tc_pend.clear();
        }
        report_structure(structure, eos, rep);
        if !eos {
            self.clear_fh_copy_records();
        }
        self.celu
            .set_doh_flag_active(self.doh_flag_active(cmvs_win));
        self.celu.reset_temporal_unit(rep);
        self.resolve_ci_first_celu(done, rep);
        if !eos {
            self.dist_m.advance_tu();
        }
    }

    pub(super) fn observe_cvs_boundary_events(
        &mut self,
        obu: &ObuEnvelope<'_>,
        previous_unit: Option<&UnitFacts>,
        opt: &ValidationOptions,
        rep: &mut ValidationReport,
    ) {
        let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
        match ty {
            ObuType::TemporalDelimiter if x.is_global() => {
                let structure = previous_unit.map_or(&[][..], |unit| &unit.structure);
                self.complete_tu(false, structure, opt, rep);
            }
            ObuType::ClosedLoopKey | ObuType::OpenLoopKey | ObuType::RasFrame => {
                if ty == ObuType::ClosedLoopKey {
                    self.start_cvs_for_xlayer(x, rep);
                    self.cmvs.note_clk();
                    self.iop.pending.has_clk = true;
                }
                if matches!(ty, ObuType::ClosedLoopKey | ObuType::OpenLoopKey) {
                    self.observe_ci_rap(x);
                    self.repair_post_rap_ci(x, rep);
                }
                self.msdo_tu_rap = true;
                self.rap.cur_rap.insert(x);
            }
            _ => {}
        }
    }

    fn start_cvs_for_xlayer(&mut self, x: ExtendedLayerId, rep: &mut ValidationReport) {
        self.cvs.start_cvs(x, rep);
        let tu = self.cvs.tu_index;
        let ci_st = self.ci_first_celu[usize::from(x.get())].get_or_insert_default();
        if ci_st.tu != Some(tu) {
            *ci_st = FirstCeluCi::default();
            ci_st.tu = Some(tu);
        }
        for (k, base) in &mut self.ops_delay {
            if (k.xlayer == x || k.xlayer.is_global()) && base.tu == tu {
                base.scope.cvs_epoch = self.cvs.gen_epoch(k.xlayer);
            }
        }
        self.flush_scan_scope(x, tu, rep);
        if !x.is_global() {
            self.flush_scan_scope(GLOBAL_XLAYER_ID, tu, rep);
        }
        self.prune_tc_and_emit_pending(x, tu, rep);
        self.seq_fps
            .retain(|(kx, _), r| !(*kx == x || kx.is_global()) || r.tu >= tu);
        self.cis
            .retain(|(kx, _), r| !(*kx == x || kx.is_global()) || r.tu >= tu);
        self.hdr_base
            .retain(|r| !r.association.touches_xlayer(x) || r.tu >= tu);
        self.emb_first_pic[usize::from(x.get())] = [None; 8];
        self.dist_m.reset_cvs(x, tu);
    }

    pub(super) fn note_frame_rap_refs(
        &mut self,
        prefix: &FrameHeaderPrefix,
        res: Option<SequenceHeaderId>,
        x: ExtendedLayerId,
        off: ByteOffset,
    ) {
        if !prefix.cur_mfh_id.is_zero()
            && prefix.cur_mfh_id.in_range()
            && self
                .parser
                .multi_frame_headers(x)
                .and_then(|t| t.get(prefix.cur_mfh_id))
                .is_some()
        {
            self.rap
                .note_ref(RapHlsKey::Mfh(x, prefix.cur_mfh_id.get()), x, off);
        }
        if let Some(sid) = res {
            self.rap
                .note_ref(RapHlsKey::Seq(x, u32::from(sid.get())), x, off);
        }
    }

    pub(super) fn note_seq_lcr_rap_ref(&mut self, obu: &ObuEnvelope<'_>, id: u8) {
        if id == 0 {
            return;
        }
        let x = obu.header.extended_layer_id;
        let kx = if self.hls.llcr_parents.contains_key(&(x, id)) {
            x.get()
        } else if self.hls.glcr_map(id).is_some() {
            GLOBAL_XLAYER_ID.get()
        } else {
            return;
        };
        self.rap.note_ref(RapHlsKey::Lcr(kx, id), x, obu.offset);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RapHlsKey {
    Seq(ExtendedLayerId, u32),
    Mfh(ExtendedLayerId, u32),
    Ops(u8, u8),
    Lcr(u8, u8),
    Atlas(u8, u8),
    Fg(ExtendedLayerId, u8),
    Qm(ExtendedLayerId, u8),
}

/// The random access points for which the use of one HLS object needs no check.
#[derive(Debug, Default)]
struct ReplayState {
    /// The object is available or reported for all points before this temporal unit.
    settled: u64,
    /// The later points for which the object is available or reported.
    done: BTreeSet<u64>,
}

impl ReplayState {
    fn settle_before(&mut self, end: u64) {
        if end > self.settled {
            self.settled = end;
            self.done = self.done.split_off(&end);
        }
    }
    fn finish(&mut self, rap_tu: u64) {
        if rap_tu >= self.settled {
            self.done.insert(rap_tu);
            if self.done.len() > HISTORY_LIMIT
                && let Some(oldest) = self.done.pop_first()
            {
                self.settled = oldest + 1;
            }
        }
    }
}

/// The temporal units with a random access point, and whether they have leading frames.
type RapHistory = BTreeMap<u64, bool>;

/// A use of an HLS object by an OBU of `layer`.
#[derive(Debug)]
struct HlsReference {
    key: RapHlsKey,
    layer: ExtendedLayerId,
    /// The layers that sent the object before the use in the temporal unit.
    senders: XLayerSet,
    offset: ByteOffset,
}

#[derive(Debug, Default)]
pub(super) struct RapReplayTracker {
    objects: BTreeMap<RapHlsKey, ReplayState>,
    resent: BTreeMap<RapHlsKey, XLayerSet>,
    pending: Vec<HlsReference>,
    pub(super) cur_rap: XLayerSet,
    pub(super) cur_leading: XLayerSet,
    history: [RapHistory; 32],
    history_any: RapHistory,
}

macro_rules! rap_match {
    ($k:expr => $rep:expr, $off:expr, $rap_tu:expr; $($p:pat $(if $g:expr)? => $fam:expr, $sec:expr, ($($d:tt)+);)*) => {
        match $k {
            $($p $(if $g)? => emit_err!($rep, $off, "hls/unavailable-at-random-access-point", "7.3.8.1"; "the referenced {} ({}, § {}) was last sent before the random access point at temporal unit {} and not resent in or after it; § 7.3.8.1 requires an HLS OBU referenced at a random access point to be resent in the random access point's temporal unit (or provided through external means), since decoding may start there and drop temporal units carrying leading frames", $fam, format_args!($($d)+), $sec, $rap_tu),)*
        }
    };
}

impl RapReplayTracker {
    pub(super) fn note_resend(&mut self, k: RapHlsKey, x: ExtendedLayerId) {
        self.resent.entry(k).or_default().insert(x);
    }
    pub(super) fn note_ref(&mut self, k: RapHlsKey, x: ExtendedLayerId, off: ByteOffset) {
        self.pending.push(HlsReference {
            key: k,
            layer: x,
            senders: self.resent.get(&k).copied().unwrap_or_default(),
            offset: off,
        });
    }
    /// Whether a decoder that starts at `rap_tu` gets an object that `senders` send in unit `tu`.
    fn visible(
        history: &[RapHistory; 32],
        (tu, senders, lead): (u64, XLayerSet, bool),
        rap_tu: u64,
    ) -> bool {
        !(tu != rap_tu && lead)
            && senders.iter().any(|s| {
                s.is_global()
                    || history[usize::from(s.get())]
                        .range(rap_tu..=tu)
                        .any(|(&t, &l)| t == rap_tu || !l)
            })
    }

    /// Records the points for which [`Self::visible`] is true for an object sent in unit `tu`.
    fn record(&mut self, key: RapHlsKey, (tu, senders, lead): (u64, XLayerSet, bool)) {
        let state = self.objects.entry(key).or_default();
        if senders.contains(GLOBAL_XLAYER_ID) && !lead {
            state.settle_before(tu + 1);
            return;
        }
        for s in senders.iter() {
            let history = &self.history[usize::from(s.get())];
            if lead {
                if s.is_global() || history.contains_key(&tu) {
                    state.finish(tu);
                }
                continue;
            }
            if let Some((&last, _)) = history.iter().rev().find(|(_, leading)| !**leading) {
                state.settle_before(last + 1);
            }
            for &rap_tu in history.range(state.settled..).map(|(t, _)| t) {
                state.finish(rap_tu);
            }
        }
    }

    pub(super) fn complete_tu(
        &mut self,
        tu: u64,
        opt: &ValidationOptions,
        rep: &mut ValidationReport,
    ) {
        use RapHlsKey as K;
        let lead = !self.cur_leading.is_empty();
        if !self.cur_rap.is_empty() {
            let layers = self.cur_rap.iter().map(|x| usize::from(x.get()));
            let add = |history: &mut RapHistory| {
                history.insert(tu, lead);
                if history.len() > HISTORY_LIMIT {
                    history.pop_first();
                }
            };
            add(&mut self.history_any);
            layers.for_each(|x| add(&mut self.history[x]));
        }
        for reference in core::mem::take(&mut self.pending) {
            let (key, layer, senders) = (reference.key, reference.layer, reference.senders);
            if senders.contains(layer) || senders.contains(GLOBAL_XLAYER_ID) {
                continue;
            }
            let hist = if layer.is_global() {
                &self.history_any
            } else {
                &self.history[usize::from(layer.get())]
            };
            let state = self.objects.entry(key).or_default();
            for &rap_tu in hist.range(state.settled..).map(|(t, _)| t) {
                if (tu > rap_tu && lead)
                    || state.done.contains(&rap_tu)
                    || Self::visible(&self.history, (tu, senders, lead), rap_tu)
                {
                    continue;
                }
                state.finish(rap_tu);
                if rap_suppressed(key, &opt.external_hls) {
                    continue;
                }
                rap_match! { key => rep, reference.offset, rap_tu;
                    K::Seq(x, id) => "sequence header", "7.3.8.6", ("seq_header_id {id} for obu_xlayer_id {}", x.get());
                    K::Mfh(x, id) => "multi-frame header", "7.3.8.7", ("mfhId {id} for obu_xlayer_id {}", x.get());
                    K::Ops(x, id) => "operating point set", "7.3.8.5", ("ops_id {id} for obu_xlayer_id {x}");
                    K::Lcr(x, id) if x == GLOBAL_XLAYER_ID.get() => "global layer configuration record", "7.3.8.3", ("lcr_global_config_record_id {id}");
                    K::Lcr(x, id) => "local layer configuration record", "7.3.8.3", ("lcr_local_id {id} for obu_xlayer_id {x}");
                    K::Atlas(x, id) => "local atlas segment", "7.3.8.4", ("atlas_segment_id {id} for obu_xlayer_id {x}");
                    K::Fg(_, s) => "film grain model", "7.3.8.8", ("fgm_id {s}");
                    K::Qm(_, lv) => "quantizer matrix level", "7.3.8.9", ("custom quantizer matrix level {lv}");
                }
            }
        }
        for (key, senders) in core::mem::take(&mut self.resent) {
            self.record(key, (tu, senders, lead));
        }
        self.cur_rap.clear();
        self.cur_leading.clear();
    }
}

fn rap_suppressed(key: RapHlsKey, ext: &ExternalHlsMode) -> bool {
    match ext {
        ExternalHlsMode::Disabled => false,
        ExternalHlsMode::Objects(o) => match key {
            RapHlsKey::Seq(x, id) => {
                SequenceHeaderId::try_new(id).is_some_and(|id| o.sequences.contains_key(&(x, id)))
            }
            RapHlsKey::Ops(x, id) => o
                .operating_points
                .contains_key(&(ExtendedLayerId::from_bits(x), id)),
            _ => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a long stream of random access points. Returns the number of findings.
    fn run(units: u64, resend: impl Fn(u64) -> bool, refer: impl Fn(u64) -> bool) -> usize {
        let x = ExtendedLayerId::from_bits(0);
        let key = RapHlsKey::Seq(x, 0);
        let (mut tracker, mut rep) = (RapReplayTracker::default(), ValidationReport::default());
        for tu in 0..units {
            tracker.cur_rap.insert(x);
            if resend(tu) {
                tracker.note_resend(key, x);
            }
            if refer(tu) {
                tracker.note_ref(key, x, ByteOffset::new(tu));
            }
            tracker.complete_tu(tu, &ValidationOptions::default(), &mut rep);
            let state = &tracker.objects[&key];
            assert!(state.done.len() <= HISTORY_LIMIT);
            assert!(tracker.history_any.len() <= HISTORY_LIMIT);
        }
        rep.diagnostics.len()
    }

    #[test]
    fn the_replay_state_of_a_long_stream_is_bounded() {
        let units = 3 * HISTORY_LIMIT;
        let all = units as u64;
        assert_eq!(run(all, |_| true, |_| true), 0);
        assert_eq!(run(all, |tu| tu % 100 == 0, |tu| tu % 100 == 0), 0);
        assert_eq!(run(all, |tu| tu == 0, |_| true), units - 1);
        assert_eq!(
            run(all, |tu| tu == 0, |tu| tu == all - 1),
            HISTORY_LIMIT,
            "only the newest points"
        );
    }
}
