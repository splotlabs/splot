// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header validation checks.

use super::*;

pub(super) type FhCopyRec = (bool, RecordedFrameHeaderBits, TileGroupLayout, Option<u32>);

impl ValidatorContext {
    pub(super) fn observe_frame_bearing_obu(
        &mut self,
        obu: &Env<'_>,
        first_pic: bool,
        first_tg: Option<bool>,
        opt: &Opt,
        rep: &mut Rep,
    ) -> Option<FrameHeaderCore> {
        let (x, ty, off) = (
            obu.header.extended_layer_id,
            obu.header.obu_type,
            obu.offset,
        );
        self.frames_in_tu.insert(x);
        let mut r = BitReader::new(obu.payload, obu.payload_offset());
        let prefix = if ty.is_tile_group() {
            parse_tile_group_prefix(&mut r, ty, Some(first_pic))
                .ok()
                .and_then(|g| g.frame_header)
        } else {
            parse_frame_header_prefix(&mut r, ty, Some(first_pic)).ok()
        }?;
        let res = self
            .hls
            .resolve_frame_header_reference(&prefix, obu, opt, rep);
        self.note_frame_rap_refs(&prefix, res, x, off);
        let Some(sid) = res else {
            self.apply_qm_reset(obu, first_pic, None, None);
            return None;
        };
        if prefix.is_key_frame && !x.is_global() {
            self.activate_glcr_ref(x, sid);
        }
        let xi = usize::from(x.get());
        check_err!(!ext_declares_seq(opt) && self.confirmed_x.contains(x) && self.active_seq[xi].is_some_and(|p| p != sid) && self.confirmed_cvs[xi] == self.cvs.started_tu[xi] => rep, off, "hls/multiple-active-sequence-headers", "7.3.6"; "obu_xlayer_id {} activates sequence header {} while sequence header {} is still active for the same coded video sequence; only one sequence header may remain active until a CLK starts a new coded video sequence", x.get(), sid.get(), self.active_seq[xi].map_or(0, SeqId::get));
        let (prev, newly) = (self.active_seq[xi].replace(sid), self.confirmed_x.insert(x));
        (self.confirmed_cvs[xi], self.confirmed_tu[xi]) =
            (self.cvs.started_tu[xi], Some(self.cvs.tu_index));
        if let Some(act) = self.hls.sequence(x, sid) {
            if act.offset.is_none() {
                self.seq_fps
                    .entry((x, sid))
                    .or_insert((act.fingerprint, self.cvs.tu_index));
            }
            self.confirmed_limits[xi] = Some((
                act.header.general.max_tlayer_id,
                act.header.general.max_mlayer_id,
            ));
        }
        let is_clk = ty == ObuType::ClosedLoopKey;
        if prev != Some(sid) || newly {
            self.on_seq_activation(x, off, opt, rep);
        } else if is_clk {
            self.note_iop_activation(x, off, opt);
        }
        if (prev != Some(sid) || newly || is_clk) && !ext_declares_seq(opt) {
            self.retro_distinct_m(x, off.saturating_add(1), rep);
        }
        self.check_monotonic_order(x, off, opt, rep);
        self.check_seq_delay_sum(x, off, opt, rep);
        if self
            .frame_unit
            .commits_pending_ref_update(obu, frame_seg_role(ty, first_tg, None))
        {
            self.commit_pending_ref();
            self.prepare_ref_for_frame(x, ty, first_pic);
        }
        let Some(seq) = self.hls.sequence_header(x, sid) else {
            self.apply_qm_reset(obu, first_pic, Some(sid), None);
            return None;
        };
        let mut core = init_core_from_prefix(&prefix, ty, first_pic);
        let mfh = self
            .hls
            .mfh(x, prefix.cur_mfh_id)
            .filter(|m| m.mfh_seq_header_id == sid);
        let known_ref = self.ref_layer(x).filter(|l| !l.has_unknown_active_slots());
        let parsed = if seq.is_core_ready() {
            parse_core_body_in_layers(
                &mut r,
                &mut core,
                seq,
                mfh,
                known_ref,
                obu.header.embedded_layer_id,
                obu.header.temporal_layer_id,
            )
        } else {
            Ok(())
        };
        core.consumed_bits = r.consumed_bits() - u64::from(ty.is_tile_group());
        let parsed = parsed.map(|()| &core);
        self.apply_qm_reset(obu, first_pic, Some(sid), parsed.as_ref().ok().copied());
        let (fg_slot, mut qm_mask) = self
            .hls
            .layer(x)
            .and_then(|st| {
                let seq = &st.sequences[usize::from(sid.get())].as_ref()?.header;
                let mfh = st
                    .mfh
                    .get(prefix.cur_mfh_id)
                    .filter(|m| m.mfh_seq_header_id == sid);
                Some(frame_core_checks(
                    obu,
                    parsed.as_ref().copied(),
                    &mut r,
                    seq,
                    mfh,
                    &mut self.allocs,
                    st,
                    opt,
                    rep,
                ))
            })
            .unwrap_or((None, 0));
        if let Some(slot) = fg_slot {
            self.rap.note_ref(RapHlsKey::Fg(x, slot), x, off);
        }
        while qm_mask != 0 {
            let lv = qm_mask.trailing_zeros() as u8;
            qm_mask &= qm_mask - 1;
            self.rap.note_ref(RapHlsKey::Qm(x, lv), x, off);
        }
        parsed.is_ok().then_some(core)
    }

    pub(super) fn observe_frame_header_copy(
        &mut self,
        obu: &Env<'_>,
        core: Option<&FrameHeaderCore>,
        b: Option<FrameBoundary>,
        rep: &mut Rep,
    ) {
        let b = opt_or!(b);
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
                    s.0 = false;
                }
                if b == FrameBoundary::OpensNewUnit
                    && is_tg
                    && record_first_fh(
                        &mut self.fh_copy[xi].get_or_insert_default()[m][t],
                        obu,
                        core,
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
                        .filter(|r| r.0)
                {
                    check_fh_copy(obu, rec, rep);
                }
            }
        }
    }

    pub(super) fn clear_fh_copy_records(&mut self) {
        for x in core::mem::take(&mut self.fh_copy_x).iter() {
            if let Some(l) = self.fh_copy[usize::from(x.get())].as_deref_mut() {
                l.iter_mut().flatten().flatten().for_each(|s| s.0 = false);
            }
        }
    }
}

impl HlsAvailabilityStore {
    pub(super) fn resolve_frame_header_reference(
        &self,
        prefix: &FrameHeaderPrefix,
        obu: &Env<'_>,
        opt: &Opt,
        rep: &mut Rep,
    ) -> Option<SeqId> {
        let off = obu.offset;
        if prefix.cur_mfh_id.is_zero() {
            let raw = prefix.seq_header_id_in_frame_header?;
            if raw >= MAX_SEQ_NUM {
                emit_err!(rep, off, "frame-header/seq-header-id-out-of-range", "6.17"; "seq_header_id_in_frame_header {raw} must be less than MAX_SEQ_NUM ({MAX_SEQ_NUM})");
                return None;
            }
            return self.resolve_sequence_header(raw, obu, opt, rep);
        }
        let cur = prefix.cur_mfh_id;
        if !cur.in_range() {
            emit_err!(rep, off, "frame-header/cur-mfh-id-out-of-range", "6.17"; "cur_mfh_id {} must be less than MAX_MFH_NUM ({MAX_MFH_NUM})", cur.get());
            return None;
        }
        let Some(rec) = self.mfh(obu.header.extended_layer_id, cur) else {
            check_err!(!opt.has_external_hls() => rep, off, "hls/unavailable-multi-frame-header", "7.3.8.7"; "frame header references cur_mfh_id {}, but no multi-frame header with that id is available in-band (external HLS is disabled)", cur.get());
            return None;
        };
        let (mm, mt) = (rec.mfh_mlayer_id, rec.mfh_tlayer_id);
        let res =
            self.resolve_sequence_header(u32::from(rec.mfh_seq_header_id.get()), obu, opt, rep);
        if let Some(sid) = res
            && let Some(h) = self.sequence_header(obu.header.extended_layer_id, sid)
        {
            let (g, fm, ft) = (
                h.general,
                obu.header.embedded_layer_id,
                obu.header.temporal_layer_id,
            );
            check_err!(!g.mlayer_dependency_map.depends_on(fm, mm) => rep, off, "frame-header/mfh-mlayer-dependency-missing", "7.3.8.7"; "frame header at obu_mlayer_id {} references multi-frame header {} recorded at obu_mlayer_id {}, but the loaded sequence header {}'s MLayerDependencyMap[{}][{}] is 0 (§ 6.17.2)", fm.get(), cur.get(), mm.get(), sid.get(), fm.get(), mm.get());
            check_err!(!g.tlayer_dependency_map.depends_on(fm, ft, mt) => rep, off, "frame-header/mfh-tlayer-dependency-missing", "7.3.8.7"; "frame header at obu_tlayer_id {} references multi-frame header {} recorded at obu_tlayer_id {}, but the loaded sequence header {}'s TLayerDependencyMap[{}][{}][{}] is 0 (§ 6.17.2)", ft.get(), cur.get(), mt.get(), sid.get(), fm.get(), ft.get(), mt.get());
        }
        res
    }
}

#[expect(clippy::too_many_arguments)]
fn frame_core_checks(
    obu: &Env<'_>,
    parsed: Result<&FrameHeaderCore, &Error>,
    r: &mut BitReader<'_>,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    allocs: &mut FrameAllocations,
    st: &LayerHls,
    opt: &Opt,
    rep: &mut Rep,
) -> (Option<u8>, u16) {
    let (off, ty) = (obu.offset, obu.header.obu_type);
    check_err!(ty == ObuType::RasFrame && seq.inter.as_ref().is_some_and(|i| i.long_term_frame_id_bits == 0) => rep, off, "frame-header/ras-requires-long-term-frame-id-bits", "6.4.6"; "OBU_RAS_FRAME is present, but the active sequence header has long_term_frame_id_bits == 0");
    if matches!(ty, ObuType::Switch | ObuType::RasFrame) {
        let cur = obu.header.embedded_layer_id;
        for raw in 0..MAX_NUM_MLAYERS {
            let m = MId::from_bits(raw as u8);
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
            rep.err(rule, "6.17.7.2", off, kind.to_string());
            return (None, 0);
        }
        Err(_) => return (None, 0),
    };
    check_err!(c.status.is_truncated_in_modeled_region() => rep, off, "frame-header/truncated-frame-header", "6.2.1"; "the OBU payload ends inside the frame header before mandatory frame_header_info() syntax (§5.18.2) could be read (parse stopped: {}); the §6.2.1 OBU payload must contain every mandatory frame-header syntax element", c.status.label());
    if let Some(msg) = c
        .sef_trailing_bits
        .and_then(splot_core::headers::frame::SefTrailingBits::violation_message)
    {
        emit_err!(rep, off, "frame-header/sef-trailing-bits-invalid", "6.2.3"; "the show-existing-frame OBU payload's §5.2.3 trailing_bits() is malformed: {msg}");
    }
    if let (Some(idx), Some(si)) = (c.bridge_frame_ref_idx, seq.inter.as_ref()) {
        check_err!(idx >= u32::from(si.num_ref_frames) => rep, off, "frame-header/bridge-ref-index-out-of-range", "6.17.2"; "bridge_frame_ref_idx {idx} must be less than NumRefFrames {}", si.num_ref_frames);
    }
    if let Some(inter) = c.inter.as_ref() {
        if let Some(ntr) = inter.num_total_refs {
            if let Some(si) = seq.inter.as_ref() {
                let act = 7u32.min(u32::from(si.num_ref_frames));
                check_err!(ntr > act => rep, off, "frame-header/num-total-refs-out-of-range", "6.17.2"; "num_total_refs {ntr} must be <= ActiveNumRefFrames {act} = Min(7, NumRefFrames {})", si.num_ref_frames);
            }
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
            && c.status == FrameHeaderParseStatus::IntraHeaderComplete
            && c.frame_is_intra == Some(true)
        {
            tile_group_structure_checks(
                obu,
                r,
                TileGroupLayout::from(ti),
                ti.tile_size_bytes,
                true,
                rep,
            );
        }
    }
    let qm_mask = c
        .setup_qm_params
        .as_ref()
        .map_or(0, |qm| frame_qm_ref_checks(qm, seq, &st.qm, opt, obu, rep));
    if let Some(ccso) = c.ccso_params.as_ref() {
        frame_ccso_params_checks(ccso, obu, rep);
    }
    let fg_slot = c
        .sef_film_grain
        .as_ref()
        .or_else(|| c.intra_tail.as_ref().map(|t| &t.film_grain))
        .and_then(|fg| frame_fg_ref_checks(*fg, &st.fg_avail, seq, opt, obu, rep));
    if let (Some(nref), Some(rf)) = (
        seq.inter.as_ref().map(|i| u32::from(i.num_ref_frames)),
        c.refresh_frame_flags,
    ) && let Some(all_p1) = 1u32.checked_shl(nref)
    {
        check_err!(rf >= all_p1 => rep, off, "frame-header/frame-to-refresh-out-of-range", "6.17.2"; "refresh_frame_flags {rf:#x} sets a reference slot at or beyond NumRefFrames {nref} (frame_to_refresh must be less than NumRefFrames)");
        check_err!(c.frame_type == Some(FrameType::IntraOnly) && nref > 1 && rf == all_p1 - 1 => rep, off, "frame-header/intra-only-refresh-all-slots", "6.17.2"; "an INTRA_ONLY_FRAME with NumRefFrames {nref} must not set refresh_frame_flags to all slots");
    }
    (fg_slot, qm_mask)
}

fn check_fh_copy(obu: &Env<'_>, rec: &FhCopyRec, rep: &mut Rep) {
    let mut r = BitReader::new(obu.payload, obu.payload_offset());
    if r.read_bit().ok() != Some(0) {
        return;
    }
    if opt_or!(r.read_bit().ok()) == 0 {
        tile_group_structure_checks(obu, &mut r, rec.2, rec.3, false, rep);
        return;
    }
    let (sb, sbit, nb) = (
        r.byte_offset(),
        u64::from(r.bit_offset().get()),
        rec.1.num_frame_header_bits(),
    );
    let out = parse_frame_header_copy(&mut r, &rec.1);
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
            tile_group_structure_checks(obu, &mut sr, rec.2, rec.3, false, rep);
        }
    }
}

fn record_first_fh(
    slot: &mut Option<FhCopyRec>,
    obu: &Env<'_>,
    core: Option<&FrameHeaderCore>,
) -> bool {
    let c =
        opt_or!(core.filter(|c| c.status == FrameHeaderParseStatus::IntraHeaderComplete) => false);
    let ti = opt_or!(c.tile_info.as_ref() => false);
    let mut r = BitReader::new(obu.payload, obu.payload_offset());
    if r.read_bit().ok() != Some(1) {
        return false;
    }
    let (layout, tsb) = (TileGroupLayout::from(ti), ti.tile_size_bytes);
    if let Some(ex) = slot.as_mut() {
        if ex.1.record_into(&mut r, c.consumed_bits).is_err() {
            ex.0 = false;
            return false;
        }
        (ex.0, ex.2, ex.3) = (true, layout, tsb);
    } else {
        *slot = Some((
            true,
            opt_or!(RecordedFrameHeaderBits::record(&mut r, c.consumed_bits).ok() => false),
            layout,
            tsb,
        ));
    }
    true
}

pub(super) fn is_frame_bearing(ty: ObuType) -> bool {
    ty.is_tile_group() || ty.is_sef() || ty.is_tip_frame() || ty == ObuType::BridgeFrame
}
