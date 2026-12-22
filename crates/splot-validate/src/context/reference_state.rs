// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Tile-group checks and § 7.23 reference-frame checks.

use super::*;

pub(super) fn tile_group_structure_checks(
    obu: &ObuEnvelope<'_>,
    reader: &mut BitReader<'_>,
    tiles: TileGroupFacts,
    is_first: bool,
    rep: &mut ValidationReport,
) {
    use TileFramingDefect as D;
    let (off, num_tiles) = (obu.offset, tiles.layout.num_tiles);
    let mut actives = Vec::new();
    let actives = tiles.use_bru.then_some(&mut actives);
    let size = obu.payload.len() as u64;
    let Ok(st) = parse_tile_group_structure_with_bru(reader, tiles.layout, size, actives) else {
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
    let tsb = match tiles.tile_size_bytes {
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
    let anchor = ByteOffset::new(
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

pub(super) fn frame_tile_info_checks(
    t: &TileInfo,
    obu: &ObuEnvelope<'_>,
    rep: &mut ValidationReport,
) {
    let off = obu.offset;
    check_err!(t.tile_cols > MAX_TILE_COLS => rep, off, "frame-header/tile-cols-out-of-range", "6.17.7.2"; "tile_info() derives TileCols {}, which must be less than or equal to MAX_TILE_COLS ({MAX_TILE_COLS})", t.tile_cols);
    check_err!(t.tile_rows > MAX_TILE_ROWS => rep, off, "frame-header/tile-rows-out-of-range", "6.17.7.2"; "tile_info() derives TileRows {}, which must be less than or equal to MAX_TILE_ROWS ({MAX_TILE_ROWS})", t.tile_rows);
    check_err!(u64::from(t.context_update_tile_id) >= u64::from(t.tile_cols) * u64::from(t.tile_rows) => rep, off, "frame-header/context-update-tile-id-out-of-range", "6.17.7.2"; "context_update_tile_id {} must be less than TileCols * TileRows ({} * {})", t.context_update_tile_id, t.tile_cols, t.tile_rows);
}

pub(super) fn frame_ccso_params_checks(
    ccso: &CcsoParams,
    obu: &ObuEnvelope<'_>,
    rep: &mut ValidationReport,
) {
    let off = obu.offset;
    for (plane, p) in ccso.planes.iter().enumerate() {
        check_err!(p.ccso_ext_filter == Some(7) => rep, off, "frame-header/ccso-ext-filter-reserved", "6.17.7.8"; "ccso_ext_filter for plane {plane} is 7, which is the reserved value §6.17.7.8 forbids");
        if let Some(mb) = p.ccso_max_band_log2 {
            check_err!((1u32 << u32::from(mb)) > CCSO_BAND_NUM => rep, off, "frame-header/ccso-max-band-out-of-range", "6.17.7.8"; "ccso_max_band_log2 for plane {plane} is {mb}, so 1 << ccso_max_band_log2 == {} exceeds CCSO_BAND_NUM ({CCSO_BAND_NUM})", 1u32 << u32::from(mb));
        }
    }
}

impl ValidatorContext {
    pub(super) fn celu_role_for(obu: &ObuEnvelope<'_>) -> CeluRole {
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

    pub(super) fn frame_celu_facts(&self, obu: &ObuEnvelope<'_>, frame: &FrameFacts) -> CeluFrame {
        let core = frame.core();
        CeluFrame {
            boundary: frame.boundary.unwrap_or(FrameBoundary::OpensNewUnit),
            output: frame.output,
            order_hint: core.and_then(|c| c.order_hint_lsb),
            order_hint_bits: core
                .and_then(|_| self.active_sequence(obu.header.extended_layer_id))
                .map(|s| u32::from(s.inter.order_hint_bits)),
        }
    }

    fn ref_slot(&self, x: ExtendedLayerId, i: usize) -> RefSlotState {
        self.parser
            .references(x)
            .map_or(RefSlotState::Unknown, |l| l.slot(i))
    }

    pub(super) fn ref_state_checks(
        &self,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
        rep: &mut ValidationReport,
    ) {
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
            && let Some(l) = self.parser.references(x)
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
        let reference = |i: usize| {
            let slot = *inter.ref_frame_idx.get(i)?;
            Some(self.ref_slot(x, slot as usize))
        };
        for (plane, p) in c.lr_params.iter().flat_map(|lr| &lr.planes).enumerate() {
            let Some(i) = p.rst_ref_pic_idx else { continue };
            let has_no_filters = |f: &RefSlotFacts| f.lr_filter_plane(plane).is_none();
            check_err!(reference(i.into()).is_none_or(|s| s.facts().is_some_and(has_no_filters)) => rep, off, "frame-header/lr-ref-without-frame-filters", "6.17.7.7"; "temporal_pred_flag is 1 for plane {plane}, but rst_ref_pic_idx {i} selects no reference with RefFrameFiltersOn equal to 1");
        }
        let size_in_8x8 = |width: u32, height: u32| (width.div_ceil(8), height.div_ceil(8));
        let size = c.frame_size.map(|s| size_in_8x8(s.width, s.height));
        for (plane, p) in c.ccso_params.iter().flat_map(|c| &c.planes).enumerate() {
            use RefSlotState::Valid;
            let Some(i) = p.ccso_ref_idx else { continue };
            let defect = match reference(i as usize) {
                None => "it is not less than NumTotalRefs",
                Some(Valid(f)) if !f.ccso_planes[plane] => "SavedCcsoPlanes is 0",
                Some(Valid(f)) if f.order_hint == RESTRICTED_ORDER_HINT => {
                    "RefOrderHint is RESTRICTED_OH"
                }
                Some(Valid(f))
                    if p.sb_reuse_ccso && size != Some(size_in_8x8(f.width, f.height)) =>
                {
                    "RefMiRows or RefMiCols differs"
                }
                _ => continue,
            };
            emit_err!(rep, off, "frame-header/ccso-ref-not-reusable", "6.17.7.8"; "ccso_ref_idx {i} for plane {plane} selects no reusable reference: {defect}");
        }
        if inter
            .tip_frame_mode
            .is_some_and(|m| m != TipFrameMode::Disabled)
            && let Some(oh) = c.order_hint
            && let Some(st) = self.parser.references_for_frame(obu, c)
            && let Some([(ps, past), (fs, fut)]) = st.tip_reference_pair(oh, &inter.ref_frame_idx)
        {
            check_err!(!past.is_motion_field_eligible_by_frame_type() && !fut.is_motion_field_eligible_by_frame_type() => rep, off, "frame-header/tip-ref-pair-ineligible-frame-type", "7.9"; "TIP frame has no inter-eligible reference in its ClosestPast (slot {ps}, {}) / ClosestFuture (slot {fs}, {}) pair (§7.9 / §7.10.1 requires is_ref_motion_field_eligible_by_frame_type for at least one of the two — neither KEY_FRAME nor INTRA_ONLY_FRAME)", past.frame_type.label(), fut.frame_type.label());
        }
    }
}
