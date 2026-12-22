// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Quantizer-matrix, film-grain, content-interpretation, metadata, scan-type, and timecode checks.

use splot_core::hls_state::ancillary::{FrameQmViolation, QmObserveViolation, QmSlotTable};

use super::*;

pub(super) type QuantizerMatrixState = QmSlotTable<()>;

/// The film grain model that a slot holds.
#[derive(Debug, Clone, Copy)]
pub(super) struct FilmGrainSlot {
    chroma_idc: u32,
    mlayer: EmbeddedLayerId,
    tlayer: TemporalLayerId,
}

/// The latest content interpretation of an embedded layer.
#[derive(Debug, Clone, Copy)]
pub(super) struct CiRecord {
    pub(super) content: ContentInterpretation,
    offset: ByteOffset,
    pub(super) tu: u64,
    /// The previous copy had the same scan type facts.
    same_scan: bool,
    /// The previous copy had the same timing information.
    same_timing: bool,
}

#[derive(Debug)]
pub(super) struct HdrRecord {
    pub(super) association: HdrAssociation,
    is_mdcv: bool,
    payload: MetadataPayload,
    offset: ByteOffset,
    pub(super) tu: u64,
}

#[derive(Debug)]
pub(super) struct ScanTypeRecord {
    pic_struct_type: u8,
    offset: ByteOffset,
    tu: u64,
    /// The embedded layers of each extended layer with a finding in the same temporal unit.
    reported: [u8; 32],
}

#[derive(Debug)]
pub(super) struct TimecodeRecord {
    n_frames: u16,
    offset: ByteOffset,
    tu: u64,
    xlayer: ExtendedLayerId,
    target: Option<HdrAssociation>,
    /// The embedded layers of each extended layer with a finding in the same temporal unit.
    reported: [u8; 32],
}

/// The clock fields that the latest timecode of an embedded layer carries.
#[derive(Debug)]
pub(super) struct TimecodeFields {
    /// Seconds, minutes and hours.
    present: [bool; 3],
    tu: u64,
    xlayer: ExtendedLayerId,
    target: Option<HdrAssociation>,
}

/// A finding that applies only when a target layer starts a CVS in the temporal unit.
#[derive(Debug)]
pub(super) struct PendingTimecode {
    xlayer: ExtendedLayerId,
    target: Option<HdrAssociation>,
    finding: Diagnostic,
}

/// The content interpretations in the first coded extended layer unit of a CVS.
#[derive(Debug, Default)]
pub(super) struct FirstCeluCi {
    pub(super) tu: Option<u64>,
    mlayers: MLayerSet,
    /// The embedded layers with a finding.
    reported: MLayerSet,
}

pub(super) fn frame_qm_ref_checks(
    qm: &SetupQmParams,
    seq: &SequenceHeader,
    st: &QuantizerMatrixState,
    obu: &ObuEnvelope<'_>,
    rep: &mut ValidationReport,
) -> u16 {
    use FrameQmViolation as V;
    let (fm, ft, off) = (
        obu.header.embedded_layer_id,
        obu.header.temporal_layer_id,
        obu.offset,
    );
    st.check_frame_qm_refs(qm, seq, fm, ft, true, |v| {
        match_err! { v => rep, off;
            V::LevelUnavailable { level } => "frame-header/qm-level-unavailable", "7.3.8.9", ("setup_qm_params() has using_qmatrix == 1 and references custom quantizer matrix level {level}, but no quantizer matrix OBU has made that level available (§7.3.8.9: the referenced QM levels must be available, by inclusion of a QM OBU or external means)");
            V::PlaneCountMismatch { level, recorded, expected } => "frame-header/qm-plane-count-mismatch", "6.17.6.2", ("setup_qm_params() references custom quantizer matrix level {level}, whose recorded QmNumPlanes {recorded} differs from the active sequence's NumPlanes {expected}");
            V::MlayerDependencyMissing { level, qm_mlayer } => "frame-header/qm-mlayer-dependency-missing", "6.17.6.2", ("setup_qm_params() at obu_mlayer_id {m} references custom quantizer matrix level {level} defined at embedded layer {qm_mlayer}, but the active sequence header's MLayerDependencyMap[{m}][{qm_mlayer}] is 0 (§ 6.17.6.2)", m = fm.get());
            V::TlayerDependencyMissing { level, qm_tlayer } => "frame-header/qm-tlayer-dependency-missing", "6.17.6.2", ("setup_qm_params() at obu_tlayer_id {t} references custom quantizer matrix level {level} defined at temporal layer {qm_tlayer}, but the active sequence header's TLayerDependencyMap[{m}][{t}][{qm_tlayer}] is 0 (§ 6.17.6.2)", t = ft.get(), m = fm.get());
        }
    })
}

pub(super) fn frame_fg_ref_checks(
    fg: splot_core::headers::frame::FilmGrainConfig,
    avail: &[Option<FilmGrainSlot>; MAX_FILM_GRAIN],
    seq: &SequenceHeader,
    obu: &ObuEnvelope<'_>,
    rep: &mut ValidationReport,
) -> Option<u8> {
    if !fg.apply_grain {
        return None;
    }
    let id = fg.fgm_id?;
    let slot = avail.get(usize::from(id))?;
    let off = obu.offset;
    let Some(model) = slot else {
        emit_err!(rep, off, "frame-header/film-grain-model-unavailable", "6.17.10.1"; "film_grain_config() has apply_grain == 1 and references fgm_id {id}, but no film grain OBU has set FilmGrainPresent[{id}] == 1 (no received model for that slot)");
        return None;
    };
    let (g, fm, ft) = (
        &seq.general,
        obu.header.embedded_layer_id,
        obu.header.temporal_layer_id,
    );
    let (chroma, rm, rt) = (model.chroma_idc, model.mlayer, model.tlayer);
    check_err!(!g.mlayer_dependency_map.depends_on(fm, rm) => rep, off, "frame-header/film-grain-mlayer-dependency-missing", "6.17.10.1"; "film_grain_config() at obu_mlayer_id {m} references fgm_id {id} whose film grain model was defined at embedded layer {rm}, but the active sequence header's MLayerDependencyMap[{m}][{rm}] is 0 (§ 6.17.10.1)", m = fm.get(), rm = rm.get());
    check_err!(!g.tlayer_dependency_map.depends_on(fm, ft, rt) => rep, off, "frame-header/film-grain-tlayer-dependency-missing", "6.17.10.1"; "film_grain_config() at obu_tlayer_id {t} references fgm_id {id} whose film grain model was defined at temporal layer {rt}, but the active sequence header's TLayerDependencyMap[{m}][{t}][{rt}] is 0 (§ 6.17.10.1)", t = ft.get(), rt = rt.get(), m = fm.get());
    let cid = u32::from(g.chroma_format_idc.get());
    check_err!(chroma <= 3 && chroma != cid => rep, off, "frame-header/film-grain-chroma-idc-mismatch", "6.17.10.1"; "film_grain_config() references fgm_id {id} whose film grain model has FgmChromaIdc {chroma} but the active sequence header's chroma_format_idc is {cid} (§ 6.17.10.1)");
    Some(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HdrAssociation {
    Universal,
    XLayerWide(ExtendedLayerId),
    Masks([u8; 32]),
}

impl HdrAssociation {
    fn intersect(&self, other: &Self) -> Option<Self> {
        match (self, other) {
            (Self::Universal, x) | (x, Self::Universal) => Some(*x),
            (Self::XLayerWide(a), Self::XLayerWide(b)) => (a == b).then_some(Self::XLayerWide(*a)),
            (Self::XLayerWide(x), Self::Masks(m)) | (Self::Masks(m), Self::XLayerWide(x)) => {
                let i = usize::from(x.get());
                (m[i] != 0).then(|| {
                    let mut out = [0u8; 32];
                    out[i] = m[i];
                    Self::Masks(out)
                })
            }
            (Self::Masks(a), Self::Masks(b)) => {
                let out = core::array::from_fn(|i| a[i] & b[i]);
                out.iter().any(|&v| v != 0).then_some(Self::Masks(out))
            }
        }
    }
    fn scope(&self) -> ExtendedLayerId {
        match self {
            Self::Universal => GLOBAL_XLAYER_ID,
            Self::XLayerWide(x) => *x,
            Self::Masks(m) => {
                let mut it = m.iter().enumerate().filter(|(_, v)| **v != 0);
                match (it.next(), it.next()) {
                    (Some((x, _)), None) => u8::try_from(x)
                        .ok()
                        .map_or(GLOBAL_XLAYER_ID, ExtendedLayerId::from_bits),
                    _ => GLOBAL_XLAYER_ID,
                }
            }
        }
    }
    fn describe(&self) -> String {
        match self {
            Self::Universal => "all layers".to_owned(),
            Self::XLayerWide(x) => format!("every embedded layer of obu_xlayer_id {}", x.get()),
            Self::Masks(ms) => ms
                .iter()
                .enumerate()
                .find_map(|(x, &m)| {
                    MLayerSet::from_mask(m).iter().next().map(|ml| {
                        format!(
                            "embedded layer obu_xlayer_id {x} / obu_mlayer_id {}",
                            ml.get()
                        )
                    })
                })
                .unwrap_or_else(|| "all layers".to_owned()),
        }
    }
    pub(super) fn touches_xlayer(&self, x: ExtendedLayerId) -> bool {
        match self {
            Self::Universal => true,
            Self::XLayerWide(v) => *v == x,
            Self::Masks(m) => m[usize::from(x.get())] != 0,
        }
    }
    fn includes_pair(&self, x: ExtendedLayerId, m: EmbeddedLayerId) -> bool {
        match self {
            Self::Universal => true,
            Self::XLayerWide(v) => *v == x,
            Self::Masks(ms) => (ms[usize::from(x.get())] & (1u8 << m.get())) != 0,
        }
    }
}

fn derive_hdr_assoc(
    obu: &ObuEnvelope<'_>,
    lid: u8,
    xmap: Option<u32>,
    mmaps: &[u8],
) -> Option<HdrAssociation> {
    let x = obu.header.extended_layer_id;
    match lid {
        1 if x.is_global() => Some(HdrAssociation::Universal),
        1 => Some(HdrAssociation::XLayerWide(x)),
        2 if !x.is_global() => {
            let mut ms = [0u8; 32];
            ms[usize::from(x.get())] = 1u8 << obu.header.embedded_layer_id.get();
            Some(HdrAssociation::Masks(ms))
        }
        3 => {
            let mut ms = [0u8; 32];
            if x.is_global() {
                let (xm, mut it) = (xmap?, mmaps.iter());
                for xi in 0..31u8 {
                    if xm & (1 << xi) != 0 {
                        ms[usize::from(xi)] |= *it.next()?;
                    }
                }
            } else if let [single] = mmaps {
                ms[usize::from(x.get())] = *single;
            }
            ms.iter()
                .any(|&v| v != 0)
                .then_some(HdrAssociation::Masks(ms))
        }
        _ => None,
    }
}

fn pic_struct_group(v: u8) -> Option<(u8, &'static str)> {
    match v {
        0 | 7 | 8 => Some((1, "0, 7 or 8")),
        1 | 2 | 9..=12 => Some((2, "1, 2, 9, 10, 11 or 12")),
        3..=6 => Some((3, "3, 4, 5 or 6")),
        _ => None,
    }
}
fn scan_decisive(c: &ContentInterpretation) -> (u8, bool) {
    (
        c.scan_type_idc.get(),
        c.timing_info.is_some_and(|t| !t.equal_picture_interval),
    )
}
fn max_pic_per_sec(t: TimingInfo) -> u64 {
    let d = u64::from(t.num_units_in_display_tick);
    let ticks = if t.equal_picture_interval {
        (u64::from(t.num_ticks_per_picture_minus_1.unwrap_or(0)) + 1) * d
    } else {
        d
    };
    u64::from(t.time_scale).div_ceil(ticks)
}
fn targets_cvs(t: Option<&HdrAssociation>, scope: ExtendedLayerId, x: ExtendedLayerId) -> bool {
    t.map_or(scope.is_global() || scope == x, |a| a.touches_xlayer(x))
}
fn add_scan_ci(
    found: &mut Conflicts,
    (val, req): (u8, u8),
    (est, bad): (u8, bool),
    (cx, cm, moff, coff, at): (
        ExtendedLayerId,
        EmbeddedLayerId,
        ByteOffset,
        ByteOffset,
        ByteOffset,
    ),
    (dx, same_tu): (ExtendedLayerId, bool),
) -> bool {
    let (m1, m2) = (est != 0 && est != req, matches!(val, 7 | 8) && bad);
    if m1 {
        found.add(dx, same_tu, "metadata/scan-type-ci-scan-type-mismatch", |id| diag_err!(at, id, "6.16.10"; "mps_pic_struct_type {val} (scan-type metadata at byte {moff}) requires ci_scan_type_idc equal to {req} per Table 6.18, but the content interpretation for obu_xlayer_id {} / obu_mlayer_id {} (at byte {coff}) establishes ci_scan_type_idc {est} within the coded video sequence", cx.get(), cm.get()));
    }
    if m2 {
        found.add(dx, same_tu, "metadata/scan-type-equal-picture-interval-required", |id| diag_err!(at, id, "6.16.10"; "mps_pic_struct_type {val} (scan-type metadata at byte {moff}) requires equal_picture_interval equal to 1 per Table 6.18, but the content interpretation timing_info() for obu_xlayer_id {} / obu_mlayer_id {} (at byte {coff}) signals equal_picture_interval 0", cx.get(), cm.get()));
    }
    m1 || m2
}
fn add_tc_n_frames(
    found: &mut Conflicts,
    (nf, max): (u16, u64),
    (cx, cm, coff, moff): (ExtendedLayerId, EmbeddedLayerId, ByteOffset, ByteOffset),
    same_tu: bool,
) {
    found.add(cx, same_tu, "metadata/timecode-n-frames-exceeds-rate", |id| diag_err!(moff, id, "6.16.7"; "n_frames {nf} (timecode metadata at byte {moff}) must be less than maxPicPerSecond {max} = ceil(time_scale / TicksPerPicture), which the content interpretation timing_info() for obu_xlayer_id {} / obu_mlayer_id {} (at byte {coff}) establishes with ci_timing_info_present_flag 1", cx.get(), cm.get()));
}

impl ValidatorContext {
    pub(super) fn apply_qm_reset(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_pic: bool,
        resolved: Option<SequenceHeaderId>,
        core: Option<&FrameHeaderCore>,
    ) {
        let x = obu.header.extended_layer_id;
        match obu.header.obu_type {
            ObuType::ClosedLoopKey | ObuType::OpenLoopKey if first_pic => {
                if let Some(st) = self.hls.layers[usize::from(x.get())].as_deref_mut() {
                    st.qm.reset_for_key();
                }
            }
            ObuType::RasFrame | ObuType::Switch => {
                let pres = resolved
                    .and_then(|id| self.parser.sequence(x, id))
                    .map(|s| s.header.general.mlayer_dependency_map.presence_map());
                let qm = &mut self.hls.layer_mut(x).qm;
                match core {
                    Some(c) if c.reached_qm_reset => {
                        qm.reset_for_switch_or_ras(obu.header.embedded_layer_id, pres.as_ref());
                    }
                    Some(c)
                        if obu.header.obu_type == ObuType::Switch
                            && c.restricted_prediction_switch == Some(false) => {}
                    _ => qm.poison_unconfirmed_reset(),
                }
            }
            _ => {}
        }
    }

    pub(super) fn observe_qm(
        &mut self,
        obu: &ObuEnvelope<'_>,
        qm: &QuantizerMatrixObu,
        rep: &mut ValidationReport,
    ) {
        let (x, off) = (obu.header.extended_layer_id, obu.offset);
        if let Some(st) = self.hls.layer(x) {
            match st.qm.check_observe(qm) {
                Some(QmObserveViolation::DuplicateResetBetweenFrames) => {
                    emit_err!(rep, off, "qm/duplicate-reset-between-frames", "6.12"; "a quantizer matrix OBU with qm_bit_map == 0 is only permitted as the first quantizer matrix OBU between coded frames");
                }
                Some(QmObserveViolation::DuplicateLevelBetweenFrames { overlap_mask }) => {
                    for lv in (0..NUM_CUSTOM_QMS).filter(|lv| overlap_mask & (1 << lv) != 0) {
                        let prior = st.qm.slots[lv].as_ref().map_or_else(String::new, |r| {
                            let fmt =
                                |v: Option<u8>| v.map_or_else(|| "-1".to_owned(), |n| format!("{n}"));
                            format!(" (previously specified by a quantizer matrix OBU at embedded layer {}, temporal layer {}, data_present={}, num_planes={})", fmt(r.mlayer_id), fmt(r.tlayer_id), r.data_present, r.num_planes)
                        });
                        emit_err!(rep, off, "qm/duplicate-level-between-frames", "6.12"; "quantizer matrix level {lv} is specified twice between coded frames{prior}");
                    }
                }
                None => {}
            }
        }
        self.hls.layer_mut(x).qm.apply_qm(
            obu.header.embedded_layer_id,
            obu.header.temporal_layer_id,
            qm,
            || (),
            |_| (),
        );
        if qm.qm_bit_map == 0 {
            (0..NUM_CUSTOM_QMS).for_each(|lv| self.rap.note_resend(RapHlsKey::Qm(x, lv as u8), x));
        } else {
            qm.levels
                .iter()
                .filter(|l| usize::from(l.level) < NUM_CUSTOM_QMS)
                .for_each(|l| self.rap.note_resend(RapHlsKey::Qm(x, l.level), x));
        }
    }

    pub(super) fn observe_fg(
        &mut self,
        obu: &ObuEnvelope<'_>,
        fg: &FilmGrainObu,
        rep: &mut ValidationReport,
    ) {
        let (x, off) = (obu.header.extended_layer_id, obu.offset);
        check_err!(fg.update_flags == 0 => rep, off, "film-grain/update-flags-zero", "6.13"; "fgm_update_flags must not be 0");
        check_err!(fg.chroma_idc > 3 => rep, off, "film-grain/chroma-idc-out-of-range", "6.13"; "fgm_chroma_idc {} must be <= 3", fg.chroma_idc);
        if let Some(st) = self.hls.layer(x) {
            let ov = st.fg_updated & fg.update_flags;
            for slot in (0..MAX_FILM_GRAIN).filter(|s| ov & (1 << s) != 0) {
                let prior = st.fg_avail[slot].map_or_else(String::new, |s| format!(" (previously updated by a film grain OBU at embedded layer {}, temporal layer {}, fgm_chroma_idc {})", s.mlayer.get(), s.tlayer.get(), s.chroma_idc));
                emit_err!(rep, off, "film-grain/duplicate-slot-in-coded-frame-unit", "6.13"; "film grain slot {slot} is updated more than once in the same coded frame unit{prior}");
            }
        }
        for u in &fg.models {
            let (m, slot) = (&u.model, u.slot);
            let chs: [(&str, u8, &[FilmGrainScalingPoint]); 3] = [
                ("y", m.num_y_points, &m.point_y),
                ("cb", m.num_cb_points, &m.point_cb),
                ("cr", m.num_cr_points, &m.point_cr),
            ];
            for &(ch, cnt, _) in &chs {
                check_err!(cnt > 14 => rep, off, "film-grain/scaling-points-out-of-range", "6.17.10.2"; "film grain slot {slot} num_{ch}_points {cnt} > 14");
            }
            for &(ch, _, pts) in &chs {
                for i in 1..pts.len() {
                    let v = pts[i].value;
                    check_err!(v <= pts[i - 1].value || v >= 256 => rep, off, "film-grain/scaling-point-not-increasing", "6.17.10.2"; "film grain slot {slot} {ch} scaling point {i} value {v} must be strictly greater than the previous point and less than 256");
                }
            }
            check_err!(fg.sub_x && fg.sub_y && (m.num_cb_points == 0) != (m.num_cr_points == 0) => rep, off, "film-grain/chroma-points-not-paired", "6.17.10.2"; "film grain slot {slot}: in 4:2:0, num_cb_points ({}) and num_cr_points ({}) must both be zero or both non-zero", m.num_cb_points, m.num_cr_points);
        }
        let st = self.hls.layer_mut(x);
        st.fg_updated |= fg.update_flags;
        for u in &fg.models {
            if let Some(slot) = st.fg_avail.get_mut(usize::from(u.slot)) {
                *slot = Some(FilmGrainSlot {
                    chroma_idc: fg.chroma_idc,
                    mlayer: obu.header.embedded_layer_id,
                    tlayer: obu.header.temporal_layer_id,
                });
                self.rap.note_resend(RapHlsKey::Fg(x, u.slot), x);
            }
        }
    }

    pub(super) fn observe_ci_rap(&mut self, x: ExtendedLayerId) {
        self.ci_rap_tu[usize::from(x.get())] = Some(self.cvs.tu_index);
        self.cvs.drop_rules(
            x,
            &[
                "metadata/scan-type-ci-scan-type-mismatch",
                "metadata/scan-type-equal-picture-interval-required",
                "metadata/timecode-n-frames-exceeds-rate",
            ],
        );
    }

    pub(super) fn repair_post_rap_ci(&mut self, x: ExtendedLayerId, rep: &mut ValidationReport) {
        let (xi, tu) = (usize::from(x.get()), self.cvs.tu_index);
        if self.repaired_rap_tu[xi] == Some(tu) {
            return;
        }
        self.repaired_rap_tu[xi] = Some(tu);
        let ep = self.ci_rap_tu[xi].unwrap_or(0);
        let resent: Vec<_> = self
            .cis
            .iter()
            .filter(|((cx, _), r)| (*cx == x || cx.is_global()) && r.tu >= ep)
            .map(|(&layer, r)| (layer, *r))
            .collect();
        for ((cx, cm), ci) in resent {
            if ci.same_scan {
                self.recheck_scan_after_ci(cx, cm, &ci, true, rep);
            }
            if ci.same_timing {
                self.recheck_tc_after_ci(cx, cm, &ci, true, rep);
            }
        }
    }

    pub(super) fn observe_ci(
        &mut self,
        obu: &ObuEnvelope<'_>,
        ci: ContentInterpretation,
        rep: &mut ValidationReport,
    ) {
        let (x, m, tu, off) = (
            obu.header.extended_layer_id,
            obu.header.embedded_layer_id,
            self.cvs.tu_index,
            obu.offset,
        );
        if !x.is_global() {
            self.ci_in_tu_x.insert(x);
            self.ci_in_tu[usize::from(x.get())][usize::from(m.get())].get_or_insert(off);
        }
        if let Some(nt) = ci.timing_info
            && let Some((em, et, etu)) = self.cis.iter().find_map(|(&(cx, cm), r)| {
                (cx == x && cm != m)
                    .then(|| r.content.timing_info.map(|t| (cm, t, r.tu)))
                    .flatten()
            })
        {
            let (nm, om) = (m.get(), em.get());
            macro_rules! ci_ti {
                ($($c:expr => $id:expr, $f:expr, $a:expr, $b:expr;)*) => {
                    $(if $c { defer_err!(self.cvs, x, etu, rep, off, $id, "6.4.12"; "{} {} (obu_mlayer_id {nm}) differs from {} (obu_mlayer_id {om}) in the same coded video sequence", $f, $a, $b); })*
                };
            }
            ci_ti! {
                nt.num_units_in_display_tick != et.num_units_in_display_tick => "sequence-header/timing-display-tick-mismatch", "num_units_in_display_tick", nt.num_units_in_display_tick, et.num_units_in_display_tick;
                nt.time_scale != et.time_scale => "sequence-header/timing-time-scale-mismatch", "time_scale", nt.time_scale, et.time_scale;
                nt.equal_picture_interval != et.equal_picture_interval => "sequence-header/timing-equal-picture-interval-mismatch", "equal_picture_interval", nt.equal_picture_interval, et.equal_picture_interval;
            }
            if let (Some(old_t), Some(n)) = (
                et.num_ticks_per_picture_minus_1,
                nt.num_ticks_per_picture_minus_1,
            ) {
                ci_ti! { n != old_t => "sequence-header/timing-num-ticks-mismatch", "num_ticks_per_picture_minus_1", n, old_t; }
            }
        }
        let ep = self.ci_rap_tu[usize::from(x.get())].unwrap_or(0);
        let prev = self.cis.get(&(x, m)).filter(|r| r.tu >= ep);
        let record = CiRecord {
            content: ci,
            offset: off,
            tu,
            same_scan: prev.is_some_and(|e| scan_decisive(&e.content) == scan_decisive(&ci)),
            same_timing: prev.is_some_and(|e| e.content.timing_info == ci.timing_info),
        };
        if !record.same_scan {
            self.recheck_scan_after_ci(x, m, &record, false, rep);
        }
        if !record.same_timing {
            self.recheck_tc_after_ci(x, m, &record, false, rep);
        }
        if let Some(ex) = self.cis.insert((x, m), record)
            && ex.content.information_differs(&ci)
        {
            defer_err!(self.cvs, x, ex.tu, rep, off, "content-interpretation/repeated-ci-not-identical", "6.14"; "content interpretation OBU for obu_xlayer_id {} / obu_mlayer_id {} is repeated within the coded video sequence with different information (previous copy at byte {})", x.get(), m.get(), ex.offset);
        }
    }

    pub(super) fn resolve_ci_first_celu(&mut self, tu: u64, rep: &mut ValidationReport) {
        if self.ci_in_tu_x.is_empty() {
            return;
        }
        for x in core::mem::take(&mut self.ci_in_tu_x).iter() {
            let xi = usize::from(x.get());
            let row = core::mem::take(&mut self.ci_in_tu[xi]);
            for (m, off) in row.into_iter().enumerate() {
                let (Some(off), Ok(mu)) = (off, u8::try_from(m)) else {
                    continue;
                };
                let ml = EmbeddedLayerId::from_bits(mu);
                let st = self.ci_first_celu[xi].get_or_insert_default();
                let Some(ftu) = st.tu else { continue };
                if tu == ftu {
                    st.mlayers.insert(ml);
                } else {
                    check_err!(!st.mlayers.contains(ml) && st.reported.insert(ml) => rep, off, "celu/content-interpretation-not-in-first-celu", "7.3.6"; "OBU_CONTENT_INTERPRETATION is present for obu_xlayer_id {} / obu_mlayer_id {} in a coded extended layer unit that is not the first coded extended layer unit of the coded video sequence, but the first coded extended layer unit of the sequence carried no content interpretation for that embedded layer; § 7.3.6 requires a CI present in any coded extended layer unit to also be present in the first coded extended layer unit of the sequence", x.get(), ml.get());
                }
            }
        }
    }

    pub(super) fn observe_meta_unit(
        &mut self,
        obu: &ObuEnvelope<'_>,
        lid: u8,
        xm: Option<u32>,
        mm: &[u8],
        u: &MetadataUnit,
        rep: &mut ValidationReport,
    ) {
        match &u.payload {
            MetadataPayload::HdrCll(_) | MetadataPayload::HdrMdcv(_) => {
                if let Some(assoc) = derive_hdr_assoc(obu, lid, xm, mm) {
                    self.check_hdr_unit(
                        obu,
                        assoc,
                        matches!(u.payload, MetadataPayload::HdrMdcv(_)),
                        &u.payload,
                        rep,
                    );
                }
            }
            MetadataPayload::ScanType(s) => self.check_scan_type(obu, *s, rep),
            MetadataPayload::Timecode(tc) => {
                self.check_timecode(obu, tc, derive_hdr_assoc(obu, lid, xm, mm), rep);
            }
            _ => {}
        }
    }

    fn check_hdr_unit(
        &mut self,
        obu: &ObuEnvelope<'_>,
        assoc: HdrAssociation,
        mdcv: bool,
        payload: &MetadataPayload,
        rep: &mut ValidationReport,
    ) {
        let (tu, off) = (self.cvs.tu_index, obu.offset);
        let (rep_rule, first_rule, sec, name) = if mdcv {
            (
                "metadata/hdr-mdcv-repeat-content-differs",
                "metadata/hdr-mdcv-first-coded-picture",
                "6.16.6",
                "metadata_hdr_mdcv",
            )
        } else {
            (
                "metadata/hdr-cll-repeat-content-differs",
                "metadata/hdr-cll-first-coded-picture",
                "6.16.5",
                "metadata_hdr_cll",
            )
        };
        if let HdrAssociation::Masks(masks) = assoc {
            let suf = metadata_is_suffix(obu) == Some(true);
            let build = |late: &[(ExtendedLayerId, EmbeddedLayerId)]| {
                let list = late
                    .iter()
                    .map(|(x, m)| format!("obu_xlayer_id {} / obu_mlayer_id {}", x.get(), m.get()))
                    .collect::<Vec<_>>()
                    .join(", ");
                diag_err!(off, first_rule, sec; "{name} metadata first establishes content for embedded layer(s) {list} after that embedded layer's first coded picture of the coded video sequence; it shall be indicated at the first coded picture")
            };
            let mut eager = Vec::new();
            for (xi, &mask) in masks.iter().enumerate() {
                let Ok(xu) = u8::try_from(xi) else { continue };
                let xl = ExtendedLayerId::from_bits(xu);
                let mut late = Vec::new();
                for ml in MLayerSet::from_mask(mask).iter() {
                    if self
                        .hdr_base
                        .iter()
                        .any(|r| r.is_mdcv == mdcv && r.association.includes_pair(xl, ml))
                    {
                        continue;
                    }
                    let Some(seen) = self.emb_first_pic[xi][usize::from(ml.get())] else {
                        continue;
                    };
                    if seen == tu {
                        if !suf || self.parser.completed_frame_units(xl, ml) > 0 {
                            eager.push((xl, ml));
                        }
                    } else {
                        late.push((xl, ml));
                    }
                }
                if !late.is_empty() {
                    self.cvs.defer(xl, true, build(&late), None, 0);
                }
            }
            if !eager.is_empty() {
                rep.push(build(&eager));
            }
        }
        let mut found = Conflicts::default();
        for r in &self.hdr_base {
            if r.is_mdcv == mdcv
                && r.payload != *payload
                && let Some(inter) = r.association.intersect(&assoc)
            {
                found.add(inter.scope(), r.tu == tu, rep_rule, |id| diag_err!(off, id, sec; "{name} metadata associated with {} is repeated within the coded video sequence with different content (previous copy at byte {})", inter.describe(), r.offset));
            }
        }
        found.report(&mut self.cvs, rep);
        if let Some(r) = self
            .hdr_base
            .iter_mut()
            .find(|r| r.is_mdcv == mdcv && r.association == assoc)
        {
            (r.payload, r.offset, r.tu) = (payload.clone(), off, tu);
        } else {
            let record = HdrRecord {
                association: assoc,
                is_mdcv: mdcv,
                payload: payload.clone(),
                offset: off,
                tu,
            };
            push_recent(&mut self.hdr_base, 0, record);
        }
    }

    fn check_scan_type(
        &mut self,
        obu: &ObuEnvelope<'_>,
        scan: MetadataScanType,
        rep: &mut ValidationReport,
    ) {
        let val = scan.mps_pic_struct_type;
        let (req, gdesc) = opt_or!(pic_struct_group(val));
        let (sk, tu, off) = (obu.header.extended_layer_id, self.cvs.tu_index, obu.offset);
        for (xi, obs) in self.scan_scopes.iter().enumerate() {
            let (Some(base), Ok(xu)) = (obs.front(), u8::try_from(xi)) else {
                continue;
            };
            let key = ExtendedLayerId::from_bits(xu);
            if (key == sk || key.is_global() || sk.is_global())
                && let Some((breq, bdesc)) = pic_struct_group(base.pic_struct_type)
                && breq != req
            {
                defer_err!(self.cvs, key, base.tu, rep, off, "metadata/scan-type-pic-struct-group-inconsistent", "6.16.10"; "mps_pic_struct_type {val} falls into Table 6.18 group {{{gdesc}}} but mps_pic_struct_type {} (at byte {}) established group {{{bdesc}}}; only one group is allowed for all pictures in the coded video sequence", base.pic_struct_type, base.offset);
            }
        }
        let (mut eager, mut found) = ([0u8; 32], Conflicts::default());
        for (&(cx, cm), r) in &self.cis {
            let ep = self.ci_rap_tu[usize::from(cx.get())].unwrap_or(0);
            if (sk.is_global() || cx == sk)
                && r.tu >= ep
                && add_scan_ci(
                    &mut found,
                    (val, req),
                    scan_decisive(&r.content),
                    (cx, cm, off, r.offset, off),
                    (cx, r.tu == tu),
                )
                && r.tu == tu
            {
                eager[usize::from(cx.get())] |= 1u8 << cm.get();
            }
        }
        found.report(&mut self.cvs, rep);
        let scope = &mut self.scan_scopes[usize::from(sk.get())];
        let record = ScanTypeRecord {
            pic_struct_type: val,
            offset: off,
            tu,
            reported: eager,
        };
        push_recent(scope, 1, record);
    }

    fn recheck_scan_after_ci(
        &mut self,
        cx: ExtendedLayerId,
        cm: EmbeddedLayerId,
        ci: &CiRecord,
        repair: bool,
        rep: &mut ValidationReport,
    ) {
        let (est, bad) = scan_decisive(&ci.content);
        if est == 0 && !bad {
            return;
        }
        let ep = self.ci_rap_tu[usize::from(cx.get())].unwrap_or(0);
        let keys: &[ExtendedLayerId] = if cx.is_global() {
            &[GLOBAL_XLAYER_ID]
        } else {
            &[cx, GLOBAL_XLAYER_ID]
        };
        let mut found = Conflicts::default();
        for &sk in keys {
            for o in &self.scan_scopes[usize::from(sk.get())] {
                if o.tu >= ep
                    && !(repair && (o.reported[usize::from(cx.get())] & (1u8 << cm.get())) != 0)
                    && let Some((req, _)) = pic_struct_group(o.pic_struct_type)
                {
                    add_scan_ci(
                        &mut found,
                        (o.pic_struct_type, req),
                        (est, bad),
                        (cx, cm, o.offset, ci.offset, ci.offset),
                        (sk, o.tu == self.cvs.tu_index),
                    );
                }
            }
        }
        found.report(&mut self.cvs, rep);
    }

    pub(super) fn flush_scan_scope(
        &mut self,
        sk: ExtendedLayerId,
        keep_from: u64,
        rep: &mut ValidationReport,
    ) {
        let est = self
            .cis
            .iter()
            .any(|((x, _), r)| (sk.is_global() || *x == sk) && r.content.scan_type_idc.get() != 0);
        let obs = &mut self.scan_scopes[usize::from(sk.get())];
        if !est && let Some(f) = obs.iter().find(|o| o.tu < keep_from) {
            emit_warn!(rep, f.offset, "metadata/scan-type-ci-scan-type-unestablished", "6.16.10"; "scan-type metadata with mps_pic_struct_type {} (first at byte {}) was signaled, but no content interpretation in scope established a non-zero ci_scan_type_idc within the coded video sequence; the default is ci_scan_type_idc = 0 (unspecified) per AV2 § 7.3.8.11, which satisfies no Table 6.18 restriction — a diagnostic derived from a literal reading of Table 6.18", f.pic_struct_type, f.offset);
        }
        obs.retain(|o| o.tu >= keep_from);
    }

    fn check_timecode(
        &mut self,
        obu: &ObuEnvelope<'_>,
        tc: &MetadataTimecode,
        tgt: Option<HdrAssociation>,
        rep: &mut ValidationReport,
    ) {
        let (sx, tu, off) = (obu.header.extended_layer_id, self.cvs.tu_index, obu.offset);
        let pres = [
            tc.seconds_value.is_some(),
            tc.minutes_value.is_some(),
            tc.hours_value.is_some(),
        ];
        let fields = TimecodeFields {
            present: pres,
            tu,
            xlayer: sx,
            target: tgt,
        };
        let prev = self
            .tc_inf
            .insert((sx, obu.header.embedded_layer_id), fields);
        for (i, field) in ["seconds_value", "minutes_value", "hours_value"]
            .into_iter()
            .enumerate()
        {
            if pres[i] {
                continue;
            }
            let d = diag_err!(off, "metadata/timecode-inferred-without-previous", "6.16.7"; "{field} is not present and is inferred from the previous set of clock timestamp syntax elements in decoding order, but no previous timecode in the coded video sequence carried a present {field}");
            match &prev {
                None => rep.push(d),
                Some(e) if !e.present[i] => rep.push(d),
                Some(e) if e.tu == tu => {}
                Some(_) => self.tc_pend.push(PendingTimecode {
                    xlayer: sx,
                    target: tgt,
                    finding: d,
                }),
            }
        }
        let (mut eager, mut found) = ([0u8; 32], Conflicts::default());
        for (&(cx, cm), r) in &self.cis {
            let ep = self.ci_rap_tu[usize::from(cx.get())].unwrap_or(0);
            if tgt.as_ref().is_some_and(|a| a.includes_pair(cx, cm))
                && r.tu >= ep
                && let Some(ti) = r.content.timing_info
            {
                let max = max_pic_per_sec(ti);
                if u64::from(tc.n_frames) >= max {
                    if r.tu == tu {
                        eager[usize::from(cx.get())] |= 1u8 << cm.get();
                    }
                    let target = (cx, cm, r.offset, off);
                    add_tc_n_frames(&mut found, (tc.n_frames, max), target, r.tu == tu);
                }
            }
        }
        found.report(&mut self.cvs, rep);
        let record = TimecodeRecord {
            n_frames: tc.n_frames,
            offset: off,
            tu,
            xlayer: sx,
            target: tgt,
            reported: eager,
        };
        push_recent(&mut self.tc_obs, 0, record);
    }

    fn recheck_tc_after_ci(
        &mut self,
        cx: ExtendedLayerId,
        cm: EmbeddedLayerId,
        ci: &CiRecord,
        repair: bool,
        rep: &mut ValidationReport,
    ) {
        let ti = opt_or!(ci.content.timing_info);
        let (max, ep) = (
            max_pic_per_sec(ti),
            self.ci_rap_tu[usize::from(cx.get())].unwrap_or(0),
        );
        let mut found = Conflicts::default();
        for o in &self.tc_obs {
            if o.tu >= ep
                && !(repair && (o.reported[usize::from(cx.get())] & (1u8 << cm.get())) != 0)
                && u64::from(o.n_frames) >= max
                && o.target.as_ref().is_some_and(|a| a.includes_pair(cx, cm))
            {
                let target = (cx, cm, ci.offset, o.offset);
                let same_tu = o.tu == self.cvs.tu_index;
                add_tc_n_frames(&mut found, (o.n_frames, max), target, same_tu);
            }
        }
        found.report(&mut self.cvs, rep);
    }

    pub(super) fn prune_tc_and_emit_pending(
        &mut self,
        x: ExtendedLayerId,
        keep_from: u64,
        rep: &mut ValidationReport,
    ) {
        self.tc_obs
            .retain(|o| o.tu >= keep_from || !targets_cvs(o.target.as_ref(), o.xlayer, x));
        self.tc_inf
            .retain(|_, e| e.tu >= keep_from || !targets_cvs(e.target.as_ref(), e.xlayer, x));
        self.tc_pend
            .extract_if(.., |e| targets_cvs(e.target.as_ref(), e.xlayer, x))
            .for_each(|e| rep.push(e.finding));
    }
}
