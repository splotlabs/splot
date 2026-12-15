// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-unit role mapping, tile-group checks, and § 7.23 reference-frame state tracking.

use std::borrow::Cow;

use splot_core::headers::frame::{SavedGlobalMotionOrderHints, SavedGlobalMotionParams};
use splot_core::headers::sequence::MAX_REF_FRAMES;

use super::*;

fn core_out(core: Option<&FrameHeaderCore>) -> Option<bool> {
    let c = core?;
    match (c.immediate_output_frame, c.implicit_output_frame) {
        (Some(a), Some(b)) => Some(a || b),
        (Some(true), _) | (_, Some(true)) => Some(true),
        _ => None,
    }
}

pub(super) fn frame_seg_role(ty: ObuType, first_tg: Option<bool>, out: Option<bool>) -> SegRole {
    match ty {
        ObuType::LeadingSef | ObuType::RegularSef => SegRole::SefFrame,
        ObuType::BridgeFrame => SegRole::BridgeFrame(out),
        ObuType::LeadingTip | ObuType::RegularTip => SegRole::TipFrame(out),
        _ if ty.is_tile_group() => SegRole::TileFrame(first_tg, out),
        _ => SegRole::Padding,
    }
}

pub(super) fn tile_group_structure_checks(
    obu: &Env<'_>,
    reader: &mut BitReader<'_>,
    layout: TileGroupLayout,
    tsb: Option<u32>,
    is_first: bool,
    rep: &mut Rep,
) {
    use TileFramingDefect as D;
    let (off, num_tiles) = (obu.offset, layout.num_tiles);
    let Ok(st) = parse_tile_group_structure(reader, layout, obu.payload.len() as u64) else {
        emit_err!(rep, off, "tile-group/byte-alignment-zero-bit", "6.2.4"; "the §5.19 tile_group_obu() byte_alignment() padding contains a non-zero zero_bit (§6.2.4 requires every alignment bit to be 0)");
        return;
    };
    if st.outcome == TileGroupStructureOutcome::Truncated {
        emit_err!(rep, off, "tile-group/truncated-structure", "6.2.1"; "the OBU payload ends inside the §5.19 tile_group_obu() structure (tile_start_and_end_present_flag / tg_start / tg_end / byte_alignment) before it could be read; the §6.2.1 OBU payload must contain every mandatory tile-group syntax element");
        return;
    }
    let (tg_start, tg_end) = (st.tg_start, st.tg_end);
    check_err!(is_first && st.tile_start_and_end_present_flag && tg_start != 0 => rep, off, "tile-group/first-tg-start-not-zero", "6.18"; "the first tile group codes tg_start={tg_start}, but §6.18 requires tg_start to equal TileNum at tile_group_payload, which is 0 for the first tile group of the coded frame (§5.19 mirror :3956)");
    check_err!(tg_end < tg_start => rep, off, "tile-group/tg-end-before-tg-start", "6.18"; "the tile group codes tg_end={tg_end} < tg_start={tg_start}, but §6.18 requires tg_end to be greater than or equal to tg_start");
    check_err!(st.tile_start_and_end_present_flag && num_tiles > 0 && tg_end >= num_tiles => rep, off, "tile-group/tg-end-out-of-range", "6.18"; "the tile group codes tg_end={tg_end}, which exceeds NumTiles-1={} (§6.18: tg_end is a zero-based tile index and the last tile group's tg_end is NumTiles-1)", num_tiles - 1);
    if tg_end < tg_start || (num_tiles > 0 && tg_end >= num_tiles) {
        return;
    }
    let (hb, ps) = opt_or!(st.header_bytes.zip(st.payload_size));
    let tsb = match tsb {
        Some(v) if (1..=4).contains(&v) => v,
        None if tg_end == tg_start => 1,
        _ => return,
    };
    let (start_off, end_off) = (
        usize::try_from(hb).unwrap_or(usize::MAX),
        usize::try_from(hb.saturating_add(ps)).unwrap_or(usize::MAX),
    );
    let def = opt_or!(
        obu.payload
            .get(start_off..end_off.min(obu.payload.len()))
            .and_then(|reg| check_tile_group_framing(reg, tg_start, tg_end, tsb, false))
    );
    let anchor = Off::new(
        obu.payload_offset()
            .get()
            .saturating_add(hb)
            .saturating_add(def.size_field_offset()),
    );
    match_err! { def => rep, anchor;
        D::SizeFieldTruncated { tile_num, available, .. } => "tile-payload/size-field-truncated", "5.20.1", ("the §5.20.1 tile_group_payload() size field for TileNum={tile_num} is truncated: tile_size_minus_1 le(TileSizeBytes={tsb}) needs {tsb} bytes but only {available} remain in the payload region (§4.11.5 reads exactly TileSizeBytes bytes; §6.2.1 the OBU payload must contain every mandatory tile syntax element)");
        D::TileSizeOverflowsPayload { tile_num, tile_size, tile_size_bytes, remaining, .. } => "tile-payload/tile-size-overflows-payload", "5.20.1", ("the §5.20.1 tile_group_payload() framing for TileNum={tile_num} overflows the payload region: tileSize={tile_size} + TileSizeBytes={tile_size_bytes} exceeds the {remaining} bytes still available, so the bookkeeping sz -= tileSize + TileSizeBytes (mirror :8571) would go negative");
        D::ZeroSizeTile { tile_num, .. } => "tile-payload/zero-size-tile", "8.2.4", ("the §5.20.1 tile_group_payload() framing gives TileNum={tile_num} a zero-size coded tile: init_symbol(0) starts SymbolMaxBits at -15 (§8.2.2, mirror 08:87) and the counter only decreases, so the §8.2.4 exit_symbol() requirement SymbolMaxBits >= -14 (mirror 08:342) can never be satisfied");
        _;
    }
}

pub(super) fn frame_tile_info_checks(t: &TileInfo, obu: &Env<'_>, rep: &mut Rep) {
    let off = obu.offset;
    check_err!(t.tile_cols > MAX_TILE_COLS => rep, off, "frame-header/tile-cols-out-of-range", "6.17.7.2"; "tile_info() derives TileCols {}, which must be less than or equal to MAX_TILE_COLS ({MAX_TILE_COLS})", t.tile_cols);
    check_err!(t.tile_rows > MAX_TILE_ROWS => rep, off, "frame-header/tile-rows-out-of-range", "6.17.7.2"; "tile_info() derives TileRows {}, which must be less than or equal to MAX_TILE_ROWS ({MAX_TILE_ROWS})", t.tile_rows);
    check_err!(u64::from(t.context_update_tile_id) >= u64::from(t.tile_cols) * u64::from(t.tile_rows) => rep, off, "frame-header/context-update-tile-id-out-of-range", "6.17.7.2"; "context_update_tile_id {} must be less than TileCols * TileRows ({} * {})", t.context_update_tile_id, t.tile_cols, t.tile_rows);
}

pub(super) fn frame_ccso_params_checks(ccso: &CcsoParams, obu: &Env<'_>, rep: &mut Rep) {
    let off = obu.offset;
    for (plane, p) in ccso.planes.iter().enumerate() {
        check_err!(p.ccso_ext_filter == Some(7) => rep, off, "frame-header/ccso-ext-filter-reserved", "6.17.7.8"; "ccso_ext_filter for plane {plane} is 7, which is the reserved value §6.17.7.8 forbids");
        if let Some(mb) = p.ccso_max_band_log2 {
            check_err!((1u32 << u32::from(mb)) > CCSO_BAND_NUM => rep, off, "frame-header/ccso-max-band-out-of-range", "6.17.7.8"; "ccso_max_band_log2 for plane {plane} is {mb}, so 1 << ccso_max_band_log2 == {} exceeds CCSO_BAND_NUM ({CCSO_BAND_NUM})", 1u32 << u32::from(mb));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FrameRefUpdate {
    Refresh(
        Option<usize>,
        Option<(MId, MLayerPresenceMap)>,
        u32,
        bool,
        RefSlotFacts,
        Box<(SavedGlobalMotionOrderHints, SavedGlobalMotionParams)>,
    ),
    SefNoUpdate,
    PoisonAll,
}

impl ValidatorContext {
    pub(super) fn seg_role_for(
        &self,
        obu: &Env<'_>,
        first_tg: Option<bool>,
        core: Option<&FrameHeaderCore>,
    ) -> SegRole {
        match obu.header.obu_type {
            ObuType::ContentInterpretation => SegRole::ContentInterpretation,
            ObuType::MultiFrameHeader => SegRole::MultiFrameHeader,
            ObuType::BufferRemovalTiming => SegRole::BufferRemovalTiming,
            ObuType::QuantizationMatrix => SegRole::QuantizationMatrix,
            ObuType::FilmGrain => SegRole::FilmGrain,
            ObuType::MetadataShort | ObuType::MetadataGroup => {
                SegRole::Metadata(metadata_is_suffix(obu))
            }
            ObuType::BridgeFrame => SegRole::BridgeFrame(
                self.active_seq_for(obu.header.extended_layer_id)
                    .map(|s| s.general.single_picture_header_flag),
            ),
            t => frame_seg_role(t, first_tg, core_out(core)),
        }
    }

    pub(crate) fn active_seq_for(&self, x: XId) -> Option<&SequenceHeader> {
        self.hls
            .sequence_header(x, self.active_seq[usize::from(x.get())]?)
    }

    pub(super) fn celu_role_for(obu: &Env<'_>) -> CeluRole {
        match obu.header.obu_type {
            ObuType::LayerConfigurationRecord => CeluRole::LayerConfigurationRecord,
            ObuType::OperatingPointSet => CeluRole::OperatingPointSet,
            ObuType::AtlasSegment => CeluRole::AtlasSegment,
            ObuType::SequenceHeader => CeluRole::SequenceHeader,
            ObuType::ContentInterpretation => CeluRole::ContentInterpretation,
            ObuType::BufferRemovalTiming
            | ObuType::QuantizationMatrix
            | ObuType::FilmGrain
            | ObuType::MetadataShort
            | ObuType::MetadataGroup
            | ObuType::MultiFrameHeader => CeluRole::FrameInterior,
            _ => CeluRole::Padding,
        }
    }

    pub(super) fn frame_celu_facts(
        &self,
        obu: &Env<'_>,
        core: Option<&FrameHeaderCore>,
        role: SegRole,
        boundary: Option<FrameBoundary>,
    ) -> FrameFacts {
        FrameFacts {
            boundary: boundary.unwrap_or(FrameBoundary::OpensNewUnit),
            output: match role {
                SegRole::BridgeFrame(None) => core_out(core),
                _ => role.output(),
            },
            order_hint: core.and_then(|c| c.order_hint_lsb),
            order_hint_bits: core
                .and_then(|_| self.active_seq_for(obu.header.extended_layer_id))
                .and_then(|s| s.inter.as_ref())
                .map(|i| u32::from(i.order_hint_bits)),
        }
    }

    pub(super) fn ref_layer(&self, x: XId) -> Option<&ReferenceHeaderState> {
        self.refs[usize::from(x.get())].as_deref()
    }
    pub(super) fn prepare_ref_for_frame(&mut self, x: XId, ty: ObuType, first: bool) {
        if let Some(l) = self.refs[usize::from(x.get())].as_deref_mut() {
            l.prepare_for_frame(ty, first);
        }
    }
    fn ref_slot(&self, x: XId, i: usize) -> RefSlotState {
        self.ref_layer(x)
            .map_or(RefSlotState::Unknown, |l| l.slot(i))
    }

    pub(super) fn observe_reference_state(
        &mut self,
        obu: &Env<'_>,
        first_pic: bool,
        core: Option<&FrameHeaderCore>,
        b: Option<FrameBoundary>,
        rep: &mut Rep,
    ) {
        match b {
            None | Some(FrameBoundary::ContinuesUnit) => {}
            Some(FrameBoundary::OpensNewUnit) => {
                self.commit_pending_ref();
                self.prepare_ref_for_frame(
                    obu.header.extended_layer_id,
                    obu.header.obu_type,
                    first_pic,
                );
                self.ref_state_checks(obu, core, rep);
                self.pending_ref = Some((obu.header, first_pic, self.derive_ref_update(obu, core)));
            }
            Some(FrameBoundary::Ambiguous) => {
                self.commit_pending_ref();
                self.pending_ref = Some((obu.header, first_pic, FrameRefUpdate::PoisonAll));
            }
        }
    }

    pub(super) fn commit_pending_ref(&mut self) {
        let (h, first, upd) = opt_or!(self.pending_ref.take());
        let l = self.refs[usize::from(h.extended_layer_id.get())].get_or_insert_default();
        match upd {
            FrameRefUpdate::Refresh(clk, sw, rff, kos, facts, gm) => {
                if let Some(n) = clk {
                    l.clk_reset(n);
                }
                if let Some((m, p)) = sw {
                    l.restrict_for_switch(m, p);
                }
                l.apply_refresh(rff, kos, facts);
                l.set_saved_gm(rff, kos, gm.0, gm.1);
                if clk.is_none() {
                    l.note_open_loop_frame(h.embedded_layer_id, h.obu_type, first, rff);
                }
            }
            FrameRefUpdate::SefNoUpdate => {}
            FrameRefUpdate::PoisonAll => l.poison_all(),
        }
    }

    fn effective_ref_state<'a>(
        &'a self,
        obu: &Env<'_>,
        core: &FrameHeaderCore,
    ) -> Option<Cow<'a, ReferenceHeaderState>> {
        let x = obu.header.extended_layer_id;
        let l = self.ref_layer(x)?;
        Some(self.active_seq_for(x).map_or(Cow::Borrowed(l), |s| {
            l.with_switch_restriction(
                core,
                obu.header.embedded_layer_id,
                s.general.mlayer_dependency_map.presence_map(),
            )
        }))
    }

    fn derive_ref_update(&self, obu: &Env<'_>, core: Option<&FrameHeaderCore>) -> FrameRefUpdate {
        let c = opt_or!(core.filter(|c| matches!(c.status, FrameHeaderParseStatus::IntraHeaderComplete | FrameHeaderParseStatus::InterHeaderComplete | FrameHeaderParseStatus::ShowExistingFrameComplete)) => FrameRefUpdate::PoisonAll);
        if c.show_existing_frame == Some(true) {
            return FrameRefUpdate::SefNoUpdate;
        }
        (|| -> Option<FrameRefUpdate> {
            let (base_q_idx, delta_q_u_ac, delta_q_v_ac) =
                ReferenceHeaderState::effective_quantizer(
                    self.effective_ref_state(obu, c).as_deref(),
                    c,
                )?;
            let (frame_type, sz) = (c.frame_type?, c.frame_size?);
            let (num_total_refs, oh, gm) = c.saved_global_motion_state();
            let seq = self.active_seq_for(obu.header.extended_layer_id);
            let clk_reset =
                (c.starts_cvs && obu.header.obu_type == ObuType::ClosedLoopKey).then(|| {
                    seq.and_then(|s| s.inter.as_ref())
                        .map_or(MAX_REF_FRAMES, |i| usize::from(i.num_ref_frames))
                });
            let restrict_switch = (frame_type == FrameType::Switch
                && c.restricted_prediction_switch == Some(true))
            .then_some(seq)
            .flatten()
            .map(|s| {
                (
                    obu.header.embedded_layer_id,
                    s.general.mlayer_dependency_map.presence_map(),
                )
            });
            let facts = RefSlotFacts {
                order_hint: c.order_hint?,
                order_hint_lsb: c.order_hint_lsb?,
                width: sz.width,
                height: sz.height,
                base_q_idx,
                delta_q_u_ac,
                delta_q_v_ac,
                implicit_output_frame: c.implicit_output_frame?,
                immediate_output_frame: c.immediate_output_frame?,
                frame_type,
                long_term_id: c.long_term_id.and_then(|id| u32::try_from(id).ok()),
                lr_frame_filter_class_counts: RefSlotFacts::lr_class_counts(c.lr_params.as_ref()),
                mlayer_id: obu.header.embedded_layer_id.get(),
                tlayer_id: obu.header.temporal_layer_id.get(),
                num_total_refs,
            };
            Some(FrameRefUpdate::Refresh(
                clk_reset,
                restrict_switch,
                c.refresh_frame_flags?,
                clk_reset.is_some() || is_key_or_switch(frame_type),
                facts,
                Box::new((oh, gm)),
            ))
        })()
        .unwrap_or(FrameRefUpdate::PoisonAll)
    }

    fn ref_state_checks(&self, obu: &Env<'_>, core: Option<&FrameHeaderCore>, rep: &mut Rep) {
        let c = opt_or!(core);
        let (x, off) = (obu.header.extended_layer_id, obu.offset);
        if c.show_existing_frame == Some(true)
            && let Some(i) = c.frame_to_show_map_idx
        {
            check_err!(self.ref_slot(x, i as usize) == RefSlotState::Invalid => rep, off, "frame-header/show-existing-frame-invalid-slot", "6.17.2"; "show-existing-frame references reference slot frame_to_show_map_idx {i}, but the §7.23 reference-frame buffer state proves RefValid[{i}] == 0 (the slot was invalidated by a CLK reset and not refreshed since)");
        }
        let inter = opt_or!(c.inter.as_ref());
        if let Some(&i) = inter
            .ref_frame_idx
            .iter()
            .find(|&&i| self.ref_slot(x, i as usize) == RefSlotState::Invalid)
        {
            emit_err!(rep, off, "frame-header/ref-frame-idx-invalid-slot", "6.17.2"; "inter frame ref_frame_idx names invalid reference slot {i}");
        }
        if let Some(sz) = c.frame_size && let Some(detail) = inter.ref_frame_idx.iter().find_map(|&idx| {
            let RefSlotState::Valid(f) = self.ref_slot(x, idx as usize) else { return None };
            let axes = [("Width", "width", sz.width, f.width), ("Height", "height", sz.height, f.height)];
            axes.iter().find_map(|&(u, l, cur, r)| (cur.saturating_mul(2) < r).then(|| format!("2*Frame{u} ({}) < RefFrame{u}[{idx}] ({r}) — an inter frame may upscale a reference by at most 2x in {l}", cur.saturating_mul(2))))
                .or_else(|| axes.iter().find_map(|&(u, l, cur, r)| (cur > r.saturating_mul(16)).then(|| format!("Frame{u} ({cur}) > 16*RefFrame{u}[{idx}] ({}) — an inter frame may downscale a reference by at most 16x in {l}", r.saturating_mul(16)))))
        }) {
            emit_err!(rep, off, "frame-header/ref-frame-scale-ratio", "6.17.2"; "inter frame reference scaling is out of range: {detail} (§6.17.2 requires every ref_frame_idx[i] reference to satisfy FrameWidth/16 <= RefFrameWidth <= 2*FrameWidth and likewise for height, once the frame size is determined)");
        }
        if inter.use_bru == Some(true)
            && let Some(br) = inter.bru_ref
            && let Some(&idx) = inter.ref_frame_idx.get(br as usize)
        {
            if let Some(sz) = c.frame_size
                && let RefSlotState::Valid(f) = self.ref_slot(x, idx as usize)
            {
                check_err!(f.width != sz.width || f.height != sz.height => rep, off, "frame-header/bru-ref-frame-size-mismatch", "6.17.2"; "BRU frame {}x{} does not match bru_ref={br} slot {idx} dimensions {}x{}", sz.width, sz.height, f.width, f.height);
            }
            if let Some(rff) = inter.refresh_frame_flags {
                check_err!(idx < u32::BITS && (rff & (1u32 << idx)) == 0 => rep, off, "frame-header/bru-ref-refresh-flag-unset", "6.17.2"; "BRU frame refresh_frame_flags {rff:#x} does not set bru_ref={br} slot {idx}");
            }
        }
        if obu.header.obu_type == ObuType::RasFrame
            && let Some(l) = self.ref_layer(x)
            && let Some((idx, slt)) = inter.ref_frame_idx.iter().find_map(|&idx| {
                let lt = l.slot_long_term_id(idx as usize)?;
                (!lt.is_some_and(|id| c.ref_long_term_ids.contains(&id))).then_some((idx, lt))
            })
        {
            let desc = slt.map_or_else(
                || "RefLongTermId -1 (not a long-term reference frame)".to_owned(),
                |id| format!("RefLongTermId {id}"),
            );
            emit_err!(rep, off, "frame-header/ras-ref-long-term-id-not-in-use", "6.17.2"; "OBU_RAS_FRAME ref_frame_idx selects reference slot {idx} whose modeled {desc} is not in the frame's ref_long_term_id list {:?} (§6.17.2: long_term_id_in_use(RefLongTermId[ref_frame_idx[i]]) must equal 1 — a RAS frame may reference only long-term frames it lists)", c.ref_long_term_ids);
        }
        if inter
            .tip_frame_mode
            .is_some_and(|m| m != TipFrameMode::Disabled)
            && let Some(oh) = c.order_hint
            && let Some(st) = self.effective_ref_state(obu, c)
            && let Some([(ps, past), (fs, fut)]) = st.tip_reference_pair(oh, &inter.ref_frame_idx)
        {
            check_err!(!past.is_motion_field_eligible_by_frame_type() && !fut.is_motion_field_eligible_by_frame_type() => rep, off, "frame-header/tip-ref-pair-ineligible-frame-type", "7.9"; "TIP frame has no inter-eligible reference in its ClosestPast (slot {ps}, {}) / ClosestFuture (slot {fs}, {}) pair (§7.9 / §7.10.1 requires is_ref_motion_field_eligible_by_frame_type for at least one of the two — neither KEY_FRAME nor INTRA_ONLY_FRAME)", past.frame_type.label(), fut.frame_type.label());
        }
    }
}
