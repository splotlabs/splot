// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header validation checks.

use super::*;

/// The frame header in the first tile group of a frame unit.
#[derive(Debug)]
pub(super) struct FirstFrameHeader {
    /// The record belongs to the open frame unit.
    is_current: bool,
    bits: RecordedFrameHeaderBits,
    tiles: TileGroupFacts,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TileGroupFacts {
    pub(super) layout: TileGroupLayout,
    pub(super) tile_size_bytes: Option<u32>,
    pub(super) use_bru: bool,
}

/// The facts for the tile groups of a frame with a complete header. A frame with `bru_inactive`
/// has only trailing bits after its header.
fn tile_group_facts(core: &FrameHeaderCore) -> Option<TileGroupFacts> {
    use FrameHeaderParseStatus::{InterHeaderComplete, IntraHeaderComplete};
    let bru = core.inter.as_ref().map(|i| (i.use_bru, i.bru_inactive));
    let (use_bru, inactive) = bru.unwrap_or_default();
    if !matches!(core.status, IntraHeaderComplete | InterHeaderComplete) || inactive == Some(true) {
        return None;
    }
    let tiles = core.tile_info.as_ref()?;
    Some(TileGroupFacts {
        layout: tiles.into(),
        tile_size_bytes: tiles.tile_size_bytes,
        use_bru: use_bru == Some(true),
    })
}

impl ValidatorContext {
    pub(super) fn observe_frame_bearing_obu(
        &mut self,
        obu: &ObuEnvelope<'_>,
        facts: &ObuFacts<'_>,
        frame: &FrameFacts,
        opt: &ValidationOptions,
        rep: &mut ValidationReport,
    ) {
        let (x, ty, off) = (
            obu.header.extended_layer_id,
            obu.header.obu_type,
            obu.offset,
        );
        let (Some(reference), Some(prefix)) = (facts.sequence, facts.frame_header_prefix()) else {
            return;
        };
        self.check_sequence_reference(obu, prefix, reference, opt, rep);
        let (res, first_pic) = (reference.id(), frame.first_picture_in_tu);
        self.note_frame_rap_refs(prefix, res, x, off);
        let Some(sid) = res else {
            self.apply_qm_reset(obu, first_pic, None, None);
            return;
        };
        if prefix.is_key_frame && !x.is_global() {
            self.activate_glcr_ref(x, sid);
        }
        let xi = usize::from(x.get());
        check_err!(self.confirmed_x.contains(x) && frame.previous_sequence.is_some_and(|p| p != sid) && self.confirmed_cvs[xi] == self.cvs.started_tu[xi] => rep, off, "hls/multiple-active-sequence-headers", "7.3.6"; "obu_xlayer_id {} activates sequence header {} while sequence header {} is still active for the same coded video sequence; only one sequence header may remain active until a CLK starts a new coded video sequence", x.get(), sid.get(), frame.previous_sequence.map_or(0, SequenceHeaderId::get));
        let (prev, newly) = (frame.previous_sequence, self.confirmed_x.insert(x));
        (self.confirmed_cvs[xi], self.confirmed_tu[xi]) =
            (self.cvs.started_tu[xi], Some(self.cvs.tu_index));
        if let Some(act) = self.parser.sequence(x, sid) {
            if act.offset.is_none()
                && let ExternalHlsMode::Objects(objs) = &opt.external_hls
                && let Some(ext) = objs.sequences.get(&(x, sid))
            {
                self.seq_fps.entry((x, sid)).or_insert(SequenceFingerprint {
                    fingerprint: ext.fingerprint,
                    tu: self.cvs.tu_index,
                });
            }
            self.confirmed_limits[xi] = Some((
                act.header.general.max_tlayer_id,
                act.header.general.max_mlayer_id,
            ));
        }
        let is_clk = ty == ObuType::ClosedLoopKey;
        if prev != Some(sid) || newly {
            self.on_seq_activation(x, off, rep);
        } else if is_clk {
            self.note_iop_activation(x, off);
        }
        if prev != Some(sid) || newly || is_clk {
            self.retro_distinct_m(x, off.saturating_add(1), rep);
        }
        self.check_monotonic_order(x, off, rep);
        self.check_seq_delay_sum(x, off, rep);
        self.apply_qm_reset(obu, first_pic, Some(sid), frame.core());
        let (Some(parsed), Some(seq)) = (&frame.header, self.parser.sequence(x, sid)) else {
            return;
        };
        let mfh = self
            .parser
            .multi_frame_headers(x)
            .and_then(|t| t.get(prefix.cur_mfh_id))
            .filter(|m| m.mfh_seq_header_id == sid);
        let (fg_slot, mut qm_mask) = frame_core_checks(
            obu,
            parsed.as_deref(),
            &seq.header,
            mfh,
            &mut self.allocs,
            self.hls.layer_mut(x),
            rep,
        );
        observe_switch_risk_window(
            &mut self.switch_risk,
            &mut self.switch_olk_open,
            obu,
            first_pic,
            parsed.as_deref().ok(),
            &seq.header,
            rep,
        );
        if let Some(slot) = fg_slot {
            self.rap.note_ref(RapHlsKey::Fg(x, slot), x, off);
        }
        while qm_mask != 0 {
            let lv = qm_mask.trailing_zeros() as u8;
            qm_mask &= qm_mask - 1;
            self.rap.note_ref(RapHlsKey::Qm(x, lv), x, off);
        }
    }

    pub(super) fn observe_frame_header_copy(
        &mut self,
        obu: &ObuEnvelope<'_>,
        frame: &FrameFacts,
        rep: &mut ValidationReport,
    ) {
        let b = opt_or!(frame.boundary);
        let x = obu.header.extended_layer_id;
        let (xi, m, t, is_tg) = (
            usize::from(x.get()),
            usize::from(obu.header.embedded_layer_id.get()),
            usize::from(obu.header.temporal_layer_id.get()),
            obu.header.obu_type.is_tile_group(),
        );
        match b {
            FrameBoundary::OpensNewUnit | FrameBoundary::Ambiguous => {
                if let Some(s) = self.fh_copy[xi]
                    .as_deref_mut()
                    .and_then(|l| l[m][t].as_mut())
                {
                    s.is_current = false;
                }
                if b == FrameBoundary::OpensNewUnit
                    && is_tg
                    && record_first_fh(
                        &mut self.fh_copy[xi].get_or_insert_default()[m][t],
                        obu,
                        frame.core(),
                    )
                {
                    self.fh_copy_x.insert(x);
                }
            }
            FrameBoundary::ContinuesUnit => {
                if is_tg
                    && let Some(rec) = self.fh_copy[xi]
                        .as_deref()
                        .and_then(|l| l[m][t].as_ref())
                        .filter(|r| r.is_current)
                {
                    check_fh_copy(obu, rec, rep);
                }
            }
        }
    }

    pub(super) fn clear_fh_copy_records(&mut self) {
        for x in core::mem::take(&mut self.fh_copy_x).iter() {
            if let Some(l) = self.fh_copy[usize::from(x.get())].as_deref_mut() {
                for s in l.iter_mut().flatten().flatten() {
                    s.is_current = false;
                }
            }
        }
    }

    fn check_sequence_reference(
        &self,
        obu: &ObuEnvelope<'_>,
        prefix: &FrameHeaderPrefix,
        reference: SequenceReference,
        opt: &ValidationOptions,
        rep: &mut ValidationReport,
    ) {
        let (x, off) = (obu.header.extended_layer_id, obu.offset);
        match reference {
            SequenceReference::Available(sid) => {
                if let (Some(rec), Some(seq)) = (
                    self.parser
                        .multi_frame_headers(x)
                        .and_then(|t| t.get(prefix.cur_mfh_id)),
                    self.parser.sequence(x, sid),
                ) && !prefix.cur_mfh_id.is_zero()
                {
                    let (g, cur) = (&seq.header.general, prefix.cur_mfh_id);
                    let (mm, mt) = (rec.mfh_mlayer_id, rec.mfh_tlayer_id);
                    let (fm, ft) = (obu.header.embedded_layer_id, obu.header.temporal_layer_id);
                    check_err!(!g.mlayer_dependency_map.depends_on(fm, mm) => rep, off, "frame-header/mfh-mlayer-dependency-missing", "7.3.8.7"; "frame header at obu_mlayer_id {} references multi-frame header {} recorded at obu_mlayer_id {}, but the loaded sequence header {}'s MLayerDependencyMap[{}][{}] is 0 (§ 6.17.2)", fm.get(), cur.get(), mm.get(), sid.get(), fm.get(), mm.get());
                    check_err!(!g.tlayer_dependency_map.depends_on(fm, ft, mt) => rep, off, "frame-header/mfh-tlayer-dependency-missing", "7.3.8.7"; "frame header at obu_tlayer_id {} references multi-frame header {} recorded at obu_tlayer_id {}, but the loaded sequence header {}'s TLayerDependencyMap[{}][{}][{}] is 0 (§ 6.17.2)", ft.get(), cur.get(), mt.get(), sid.get(), fm.get(), ft.get(), mt.get());
                }
            }
            SequenceReference::Unavailable(id) => report_unavailable_sequence(obu, id, opt, rep),
            SequenceReference::IdOutOfRange(raw) => {
                emit_err!(rep, off, "frame-header/seq-header-id-out-of-range", "6.17"; "seq_header_id_in_frame_header {raw} must be less than MAX_SEQ_NUM ({MAX_SEQ_NUM})");
            }
            SequenceReference::MultiFrameHeaderIdOutOfRange(cur) => {
                emit_err!(rep, off, "frame-header/cur-mfh-id-out-of-range", "6.17"; "cur_mfh_id {} must be less than MAX_MFH_NUM ({MAX_MFH_NUM})", cur.get());
            }
            SequenceReference::MultiFrameHeaderUnavailable(cur) => {
                emit_err!(rep, off, "hls/unavailable-multi-frame-header", "7.3.8.7"; "frame header references cur_mfh_id {}, but no multi-frame header with that id is available in-band (external HLS is disabled)", cur.get());
            }
        }
    }
}

pub(super) fn observe_switch_risk_window(
    risk: &mut [[u8; 8]; 32],
    olk_open: &mut [bool; 32],
    obu: &ObuEnvelope<'_>,
    first_pic: bool,
    core: Option<&FrameHeaderCore>,
    seq: &SequenceHeader,
    rep: &mut ValidationReport,
) {
    let (x, ty, off) = (
        obu.header.extended_layer_id,
        obu.header.obu_type,
        obu.offset,
    );
    let xi = usize::from(x.get());
    let olk_ended =
        olk_open[xi] && first_pic && ty.is_regular_frame() && ty != ObuType::OpenLoopKey;
    if matches!(ty, ObuType::ClosedLoopKey | ObuType::RasFrame) || olk_ended {
        risk[xi] = [0; 8];
        olk_open[xi] = false;
    }
    if ty == ObuType::OpenLoopKey {
        olk_open[xi] = true;
    }
    let Some(c) = core else {
        return;
    };
    if ty == ObuType::Switch && c.restricted_prediction_switch == Some(true) {
        let sw_m = obu.header.embedded_layer_id;
        let sw_t = obu.header.temporal_layer_id.get();
        let presence = seq.general.mlayer_dependency_map.presence_map();
        let tmap = &seq.general.tlayer_dependency_map;
        for raw_m in 0..MAX_NUM_MLAYERS {
            let m = EmbeddedLayerId::from_bits(raw_m as u8);
            if !presence.is_present(m, sw_m) {
                continue;
            }
            let mut reach = 1u8 << sw_t;
            for _ in 0..3 {
                for t in 0..4u8 {
                    if (reach & (1 << t)) == 0
                        && (0..4u8).any(|r| {
                            (reach & (1 << r)) != 0
                                && tmap.depends_on(
                                    m,
                                    TemporalLayerId::from_bits(t),
                                    TemporalLayerId::from_bits(r),
                                )
                        })
                    {
                        reach |= 1 << t;
                    }
                }
            }
            risk[xi][raw_m] |= reach;
        }
        return;
    }
    let m = usize::from(obu.header.embedded_layer_id.get());
    let t = obu.header.temporal_layer_id.get();
    let in_window = (risk[xi][m] & (1u8 << t)) != 0;
    let refine_active = seq.inter.enable_opfl_refine != 0 || seq.inter.enable_refinemv;
    if c.frame_type == Some(FrameType::Inter) && in_window && refine_active {
        check_err!(
            c.inter_tail.as_ref().is_some_and(|tail| tail.allow_bawp) => rep, off,
            "frame-header/switch-inter-allow-bawp-forbidden", "6.17.2";
            "allow_bawp must be 0 for an inter frame depending on a preceding restricted OBU_SWITCH frame unless enable_opfl_refine == 0 and enable_refinemv == 0"
        );
        check_err!(
            seq.inter.enable_refmvbank
                && c.inter.as_ref().and_then(|i| i.allow_intrabc) == Some(true) => rep, off,
            "frame-header/switch-inter-allow-intrabc-forbidden", "6.17.2";
            "allow_intrabc must be 0 for an inter frame depending on a preceding restricted OBU_SWITCH frame when enable_refmvbank == 1 unless enable_opfl_refine == 0 and enable_refinemv == 0"
        );
    }
}

fn frame_core_checks(
    obu: &ObuEnvelope<'_>,
    parsed: Result<&FrameHeaderCore, &Error>,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    allocs: &mut FrameAllocations,
    st: &LayerHls,
    rep: &mut ValidationReport,
) -> (Option<u8>, u16) {
    let (off, ty) = (obu.offset, obu.header.obu_type);
    check_err!(ty == ObuType::RasFrame && seq.inter.long_term_frame_id_bits == 0 => rep, off, "frame-header/ras-requires-long-term-frame-id-bits", "6.4.6"; "OBU_RAS_FRAME is present, but the active sequence header has long_term_frame_id_bits == 0");
    if matches!(ty, ObuType::Switch | ObuType::RasFrame) {
        let cur = obu.header.embedded_layer_id;
        for raw in 0..MAX_NUM_MLAYERS {
            let m = EmbeddedLayerId::from_bits(raw as u8);
            check_err!(m != cur && seq.general.mlayer_dependency_map.depends_on(cur, m) => rep, off, "frame-header/switch-or-ras-mlayer-dependency-not-self-contained", "6.4.1"; "{} with obu_mlayer_id {} has MLayerDependencyMap[{}][{}] != 0 in the active sequence header, but a SWITCH / RAS frame must not depend on any other embedded layer", ty.spec_name(), cur.get(), cur.get(), m.get());
        }
    }
    let (mw, mh) = (
        seq.general.max_frame_width.get(),
        seq.general.max_frame_height.get(),
    );
    let mfh_dims = mfh.and_then(|rec| rec.mfh_frame_size.map(|s| (rec.mfh_id.get(), s.width_minus_1 + 1, s.height_minus_1 + 1))).map(|(id, w, h)| {
        check_err!(w > mw || h > mh => rep, off, "frame-header/mfh-frame-size-exceeds-sequence-max", "6.17.2"; "the referenced multi-frame header (cur_mfh_id {id}) stores FrameWidth={w}, FrameHeight={h}, exceeding active sequence maximum {mw}x{mh}");
        (w, h)
    });
    allocs.check_frame(parsed.ok(), seq, obu, rep);
    let c = match parsed {
        Ok(c) => c,
        Err(Error::InvalidTileParams { kind, .. }) => {
            let rule = match kind {
                TileParamsErrorKind::TileColsOutOfRange => "frame-header/tile-cols-out-of-range",
                TileParamsErrorKind::TileRowsOutOfRange => "frame-header/tile-rows-out-of-range",
            };
            rep.push_at(
                crate::diagnostic::Severity::Error,
                rule,
                "6.17.7.2",
                off,
                kind.to_string(),
            );
            return (None, 0);
        }
        Err(Error::Unimplemented { .. } | Error::UnexpectedEof { .. }) => return (None, 0),
        Err(e) => {
            rep.push(
                syntax_error_diagnostic(e)
                    .unwrap_or_else(|| payload_parse_error_diagnostic(e, "5.18.2")),
            );
            return (None, 0);
        }
    };
    check_err!(c.status.is_truncated_in_modeled_region() => rep, off, "frame-header/truncated-frame-header", "6.2.1"; "the OBU payload ends inside the frame header before mandatory frame_header_info() syntax (§5.18.2) could be read (parse stopped: {}); the §6.2.1 OBU payload must contain every mandatory frame-header syntax element", c.status.label());
    if let Some(msg) = c
        .sef_trailing_bits
        .and_then(splot_core::headers::frame::SefTrailingBits::violation_message)
    {
        emit_err!(rep, off, "frame-header/sef-trailing-bits-invalid", "6.2.3"; "the show-existing-frame OBU payload's §5.2.3 trailing_bits() is malformed: {msg}");
    }
    let num_ref_frames = seq.inter.num_ref_frames;
    if let Some(idx) = c.bridge_frame_ref_idx {
        check_err!(idx >= u32::from(num_ref_frames) => rep, off, "frame-header/bridge-ref-index-out-of-range", "6.17.2"; "bridge_frame_ref_idx {idx} must be less than NumRefFrames {num_ref_frames}");
    }
    if let Some(inter) = c.inter.as_ref() {
        if let Some(ntr) = inter.num_total_refs {
            let act = 7u32.min(u32::from(num_ref_frames));
            check_err!(ntr > act => rep, off, "frame-header/num-total-refs-out-of-range", "6.17.2"; "num_total_refs {ntr} must be <= ActiveNumRefFrames {act} = Min(7, NumRefFrames {num_ref_frames})");
            if inter.signal_primary_ref_frame == Some(true)
                && let Some(prf) = inter.primary_ref_frame
            {
                check_err!(prf != 7 && u32::from(prf) >= ntr => rep, off, "frame-header/primary-ref-frame-out-of-range", "6.17.2"; "primary_ref_frame {prf} is neither PRIMARY_REF_NONE (7) nor < NumTotalRefs ({ntr})");
            }
        }
        if inter.use_bru == Some(true) {
            if let (Some(bru), Some(ntr)) = (inter.bru_ref, inter.num_total_refs) {
                check_err!(bru >= ntr => rep, off, "frame-header/bru-ref-out-of-range", "6.17.2"; "bru_ref {bru} must be < NumTotalRefs ({ntr}) when use_bru == 1");
            }
            check_err!(c.immediate_output_frame == Some(false) => rep, off, "frame-header/bru-without-immediate-output", "6.17.2"; "use_bru == 1 requires immediate_output_frame == 1");
        }
        check_err!(inter.has_invalid_ref_frame_idx => rep, off, "frame-header/ref-frame-idx-invalid-slot", "6.17.2"; "a ref_frame_idx[i] names an invalid or out-of-range reference slot");
    }
    if !(c.frame_size_override_flag == Some(false) && !c.cur_mfh_id.is_zero() && mfh_dims.is_some())
        && let Some(s) = c.frame_size
    {
        check_err!(s.width > mw || s.height > mh => rep, off, "frame-header/frame-size-exceeds-sequence-max", "6.17.4.1"; "frame_header_info() derives FrameWidth={}, FrameHeight={}, which exceeds the active sequence maximum {mw}x{mh}", s.width, s.height);
    }
    check_err!(c.forbidden_ref_long_term_id => rep, off, "frame-header/ref-long-term-id-reserved", "6.17.2"; "a ref_long_term_id[i] equals the reserved (1 << long_term_frame_id_bits) - 1");
    check_err!(c.immediate_output_frame == Some(false) && c.refresh_frame_flags == Some(0) => rep, off, "frame-header/refresh-frame-flags-zero-on-deferred-output", "6.17.2"; "immediate_output_frame == 0 requires refresh_frame_flags to be nonzero");
    check_err!(seq.general.still_picture && (c.frame_type.is_some_and(|ft| ft != FrameType::Key) || c.immediate_output_frame == Some(false)) => rep, off, "frame-header/still-picture-requires-key-frame", "6.17.2"; "a still_picture sequence requires a KEY_FRAME with immediate_output_frame == 1");
    if let Some(ti) = c.tile_info.as_ref() {
        frame_tile_info_checks(ti, obu, rep);
        if ty.is_tile_group()
            && let Some(facts) = tile_group_facts(c)
        {
            let mut r = BitReader::new(obu.payload, obu.payload_offset());
            if r.skip_bits(1 + c.consumed_bits).is_ok() {
                tile_group_structure_checks(obu, &mut r, facts, true, rep);
            }
        }
    }
    let qm_mask = c
        .setup_qm_params
        .as_ref()
        .map_or(0, |qm| frame_qm_ref_checks(qm, seq, &st.qm, obu, rep));
    if let Some(ccso) = c.ccso_params.as_ref() {
        frame_ccso_params_checks(ccso, obu, rep);
    }
    let fg_slot = c
        .film_grain
        .and_then(|fg| frame_fg_ref_checks(fg, &st.fg_avail, seq, obu, rep));
    let nref = u32::from(num_ref_frames);
    if let Some(rf) = c.refresh_frame_flags
        && let Some(all_p1) = 1u32.checked_shl(nref)
    {
        check_err!(rf >= all_p1 => rep, off, "frame-header/frame-to-refresh-out-of-range", "6.17.2"; "refresh_frame_flags {rf:#x} sets a reference slot at or beyond NumRefFrames {nref} (frame_to_refresh must be less than NumRefFrames)");
        check_err!(c.frame_type == Some(FrameType::IntraOnly) && nref > 1 && rf == all_p1 - 1 => rep, off, "frame-header/intra-only-refresh-all-slots", "6.17.2"; "an INTRA_ONLY_FRAME with NumRefFrames {nref} must not set refresh_frame_flags to all slots");
    }
    (fg_slot, qm_mask)
}

fn check_fh_copy(obu: &ObuEnvelope<'_>, rec: &FirstFrameHeader, rep: &mut ValidationReport) {
    let mut r = BitReader::new(obu.payload, obu.payload_offset());
    if r.read_bit().ok() != Some(0) {
        return;
    }
    if opt_or!(r.read_bit().ok()) == 0 {
        tile_group_structure_checks(obu, &mut r, rec.tiles, false, rep);
        return;
    }
    let (sb, sbit, nb) = (
        r.byte_offset(),
        u64::from(r.bit_offset().get()),
        rec.bits.num_frame_header_bits(),
    );
    let out = parse_frame_header_copy(&mut r, &rec.bits);
    match out {
        FrameHeaderCopyOutcome::Mismatch { mismatch_bit: mb } => {
            let abs = sbit.saturating_add(mb);
            let (mbyte, mbit) = (
                sb.saturating_add(abs / 8),
                BitOffset::try_new((abs % 8) as u8).unwrap_or(BitOffset::from_bits(0)),
            );
            emit_bit!(rep, mbyte, mbit, "frame-header/copy-bits-mismatch", "6.17.1"; "frame_header_copy() differs from the first tile group's frame header: header_bit[{mb}] is not equal to the bit at offset {mb} of the first frame header (NumFrameHeaderBits == {nb}); the differing bit is at byte {mbyte}, bit {mbit} (MSB-first) of the OBU payload");
        }
        FrameHeaderCopyOutcome::Truncated { available_bits: ab } => {
            emit_err!(rep, obu.offset, "frame-header/copy-bits-truncated", "6.2.1"; "the OBU payload ends inside frame_header_copy() after {ab} of {nb} header_bit f(1) reads; frame_header( isFirst == 0 ) must contain exactly NumFrameHeaderBits copied bits (§ 5.18.1), read from the § 6.2.1 OBU payload");
        }
        _ => {}
    }
    if matches!(
        out,
        FrameHeaderCopyOutcome::Matches | FrameHeaderCopyOutcome::Mismatch { .. }
    ) {
        let mut sr = BitReader::new(obu.payload, obu.payload_offset());
        if sr.skip_bits(2u64.saturating_add(nb)).is_ok() {
            tile_group_structure_checks(obu, &mut sr, rec.tiles, false, rep);
        }
    }
}

fn record_first_fh(
    slot: &mut Option<FirstFrameHeader>,
    obu: &ObuEnvelope<'_>,
    core: Option<&FrameHeaderCore>,
) -> bool {
    let c = opt_or!(core => false);
    let tiles = opt_or!(tile_group_facts(c) => false);
    let mut r = BitReader::new(obu.payload, obu.payload_offset());
    if r.read_bit().ok() != Some(1) {
        return false;
    }
    if let Some(ex) = slot.as_mut() {
        ex.is_current = ex.bits.record_into(&mut r, c.consumed_bits).is_ok();
        if !ex.is_current {
            return false;
        }
        ex.tiles = tiles;
    } else {
        *slot = Some(FirstFrameHeader {
            is_current: true,
            bits: opt_or!(RecordedFrameHeaderBits::record(&mut r, c.consumed_bits).ok() => false),
            tiles,
        });
    }
    true
}
