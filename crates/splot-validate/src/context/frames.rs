// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header validation checks.

use super::*;

impl ValidatorContext {
    pub(super) fn reset_coded_frame_window(&mut self, xlayer: ExtendedLayerId) {
        if let Some(state) = self.hls.layers[usize::from(xlayer.get())].as_deref_mut() {
            state.qm.reset_coded_frame_window();
            state.film_grain.reset_coded_frame_window();
        }
    }

    pub(super) fn observe_frame_bearing_obu(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_picture_in_tu: bool,
        is_first_tile_group: Option<bool>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) -> Option<FrameHeaderCore> {
        let xlayer = obu.header.extended_layer_id;
        let obu_type = obu.header.obu_type;
        self.frames_seen_in_tu.insert(xlayer);
        let mut reader = BitReader::new(obu.payload, obu.payload_offset());
        let prefix = if obu_type.is_tile_group() {
            parse_tile_group_prefix(&mut reader, obu_type, Some(first_picture_in_tu))
                .ok()
                .and_then(|g| g.frame_header)
        } else {
            parse_frame_header_prefix(&mut reader, obu_type, Some(first_picture_in_tu)).ok()
        }?;
        let resolved = self
            .hls
            .resolve_frame_header_reference(&prefix, obu, options, report);
        self.note_frame_rap_references(&prefix, resolved, xlayer, obu.offset);
        let Some(seq_id) = resolved else {
            self.apply_qm_reset_for_frame(obu, first_picture_in_tu, None, None);
            return None;
        };
        if prefix.is_key_frame && !xlayer.is_global() {
            self.activate_global_lcr_reference(xlayer, seq_id);
        }
        let x_idx = usize::from(xlayer.get());
        let prior_seq = self.active_sequence_by_xlayer[x_idx];
        let prior_confirmed = self.frame_confirmed_xlayers.contains(xlayer);
        if !external_declares_sequence_header(options)
            && prior_confirmed
            && let Some(prev) = prior_seq
            && prev != seq_id
            && self.frame_confirmed_activation_cvs[x_idx] == self.cvs.cvs_epoch(xlayer)
        {
            emit_err!(report, obu.offset, "hls/multiple-active-sequence-headers", "7.3.6"; "obu_xlayer_id {} activates sequence header {} while sequence header {} is still active for the same coded video sequence; only one sequence header may remain active until a CLK starts a new coded video sequence", xlayer.get(), seq_id.get(), prev.get());
        }
        let previous = self.active_sequence_by_xlayer[x_idx].replace(seq_id);
        let newly_confirmed = self.frame_confirmed_xlayers.insert(xlayer);
        self.frame_confirmed_activation_cvs[x_idx] = self.cvs.cvs_epoch(xlayer);
        self.frame_confirmed_activation_tu[x_idx] = Some(self.cvs.tu_index);
        if let Some(activated) = self.hls.sequence(xlayer, seq_id) {
            if activated.offset.is_none() {
                self.sequence_fingerprints
                    .entry((xlayer, seq_id))
                    .or_insert((activated.fingerprint, self.cvs.tu_index));
            }
            self.frame_confirmed_activated_limits[x_idx] = Some((
                activated.header.general.max_tlayer_id,
                activated.header.general.max_mlayer_id,
            ));
        }
        let is_clk = obu_type == ObuType::ClosedLoopKey;
        if previous != Some(seq_id) || newly_confirmed {
            self.on_sequence_activation(xlayer, obu.offset, options, report);
        } else if is_clk {
            self.note_annex_a_iop_activation(xlayer, obu.offset, options);
        }
        if (previous != Some(seq_id) || newly_confirmed || is_clk)
            && !external_declares_sequence_header(options)
        {
            self.retroactive_distinct_mlayer_check(xlayer, obu.offset.saturating_add(1), report);
        }
        self.check_monotonic_output_order_agreement(xlayer, obu.offset, options, report);
        self.check_seq_buffer_delay_sum(xlayer, obu.offset, options, report);
        let prelim_role = frame_seg_role(obu_type, is_first_tile_group, None);
        if self.frame_unit.commits_pending_ref_update(obu, prelim_role) {
            self.commit_pending_ref_update();
            self.reference_state
                .prepare_for_frame(xlayer, obu_type, first_picture_in_tu);
        }
        let Some(active_sequence) = self.hls.sequence_header(xlayer, seq_id) else {
            self.apply_qm_reset_for_frame(obu, first_picture_in_tu, Some(seq_id), None);
            return None;
        };
        let mut core = init_core_from_prefix(&prefix, obu_type, first_picture_in_tu);
        let parsed = if active_sequence.is_core_ready() {
            parse_core_body_in_layers(
                &mut reader,
                &mut core,
                active_sequence,
                self.hls.frame_mfh_record(xlayer, prefix.cur_mfh_id, seq_id),
                self.reference_state.known_for(xlayer),
                obu.header.embedded_layer_id,
                obu.header.temporal_layer_id,
            )
        } else {
            Ok(())
        };
        core.consumed_bits = reader.consumed_bits() - u64::from(obu_type.is_tile_group());
        let parsed = parsed.map(|()| &core);
        self.apply_qm_reset_for_frame(
            obu,
            first_picture_in_tu,
            Some(seq_id),
            parsed.as_ref().ok().copied(),
        );
        let (mut fg_slot, mut qm_mask) = (None, 0u16);
        if let Some(state) = self.hls.layer(xlayer)
            && let Some(stored) = &state.sequences[usize::from(seq_id.get())]
        {
            let mfh_record = self.hls.frame_mfh_record(xlayer, prefix.cur_mfh_id, seq_id);
            (fg_slot, qm_mask) = frame_header_core_checks(
                obu,
                parsed.as_ref().copied(),
                &mut reader,
                &stored.header,
                mfh_record,
                &mut self.frame_allocations,
                state,
                options,
                report,
            );
        }
        if let Some(slot) = fg_slot {
            self.note_rap_reference(RapHlsKey::FilmGrain { xlayer, slot }, xlayer, obu.offset);
        }
        while qm_mask != 0 {
            let level = qm_mask.trailing_zeros() as u8;
            qm_mask &= qm_mask - 1;
            self.note_rap_reference(RapHlsKey::QmLevel { xlayer, level }, xlayer, obu.offset);
        }
        parsed.is_ok().then_some(core)
    }
}

impl HlsAvailabilityStore {
    pub(super) fn resolve_frame_header_reference(
        &self,
        prefix: &FrameHeaderPrefix,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) -> Option<SequenceHeaderId> {
        let off = obu.offset;
        if prefix.cur_mfh_id.is_zero() {
            let raw = prefix.seq_header_id_in_frame_header?;
            if raw >= MAX_SEQ_NUM {
                emit_err!(report, off, "frame-header/seq-header-id-out-of-range", "6.17"; "seq_header_id_in_frame_header {raw} must be less than MAX_SEQ_NUM ({MAX_SEQ_NUM})");
                return None;
            }
            return self.resolve_sequence_header(raw, obu, options, report);
        }
        let cur = prefix.cur_mfh_id;
        if !cur.in_range() {
            emit_err!(report, off, "frame-header/cur-mfh-id-out-of-range", "6.17"; "cur_mfh_id {} must be less than MAX_MFH_NUM ({MAX_MFH_NUM})", cur.get());
            return None;
        }
        let Some(record) = self.multi_frame_header(obu.header.extended_layer_id, cur) else {
            // TODO(spec: AV2-7.3.8-HLS-AVAILABILITY): let options declare external MFHs.
            if !options.has_external_hls() {
                emit_err!(report, off, "hls/unavailable-multi-frame-header", "7.3.8.7"; "frame header references cur_mfh_id {}, but no multi-frame header with that id is available in-band (external HLS is disabled)", cur.get());
            }
            return None;
        };
        let (mfh_m, mfh_t) = (record.mfh_mlayer_id, record.mfh_tlayer_id);
        let resolved = self.resolve_sequence_header(
            u32::from(record.mfh_seq_header_id.get()),
            obu,
            options,
            report,
        );
        if let Some(seq_id) = resolved
            && let Some(header) = self.sequence_header(obu.header.extended_layer_id, seq_id)
        {
            let g = header.general;
            let (fm, ft) = (obu.header.embedded_layer_id, obu.header.temporal_layer_id);
            if !g.mlayer_dependency_map.depends_on(fm, mfh_m) {
                emit_err!(report, off, "frame-header/mfh-mlayer-dependency-missing", "7.3.8.7"; "frame header at obu_mlayer_id {} references multi-frame header {} recorded at obu_mlayer_id {}, but the loaded sequence header {}'s MLayerDependencyMap[{}][{}] is 0 (§ 6.17.2)", fm.get(), cur.get(), mfh_m.get(), seq_id.get(), fm.get(), mfh_m.get());
            }
            if !g.tlayer_dependency_map.depends_on(fm, ft, mfh_t) {
                emit_err!(report, off, "frame-header/mfh-tlayer-dependency-missing", "7.3.8.7"; "frame header at obu_tlayer_id {} references multi-frame header {} recorded at obu_tlayer_id {}, but the loaded sequence header {}'s TLayerDependencyMap[{}][{}][{}] is 0 (§ 6.17.2)", ft.get(), cur.get(), mfh_t.get(), seq_id.get(), fm.get(), ft.get(), mfh_t.get());
            }
        }
        resolved
    }
}

#[expect(clippy::too_many_arguments)]
fn frame_header_core_checks(
    obu: &ObuEnvelope<'_>,
    parsed: Result<&FrameHeaderCore, &Error>,
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    mfh_record: Option<&MultiFrameHeaderRecord>,
    allocations: &mut FrameAllocations,
    layer_state: &LayerHls,
    options: &ValidationOptions,
    report: &mut ValidationReport,
) -> (Option<u8>, u16) {
    const PRIMARY_REF_NONE: u8 = 7;
    let off = obu.offset;
    let ty = obu.header.obu_type;
    if ty == ObuType::RasFrame
        && seq
            .inter
            .as_ref()
            .is_some_and(|i| i.long_term_frame_id_bits == 0)
    {
        emit_err!(report, off, "frame-header/ras-requires-long-term-frame-id-bits", "6.4.6"; "OBU_RAS_FRAME is present, but the active sequence header has long_term_frame_id_bits == 0");
    }
    if matches!(ty, ObuType::Switch | ObuType::RasFrame) {
        let curr = obu.header.embedded_layer_id;
        let map = &seq.general.mlayer_dependency_map;
        for raw_m in 0..MAX_NUM_MLAYERS {
            let m = EmbeddedLayerId::from_bits(raw_m as u8);
            if m != curr && map.depends_on(curr, m) {
                emit_err!(report, off, "frame-header/switch-or-ras-mlayer-dependency-not-self-contained", "6.4.1"; "{} with obu_mlayer_id {} has MLayerDependencyMap[{}][{}] != 0 in the active sequence header, but a SWITCH / RAS frame must not depend on any other embedded layer", ty.spec_name(), curr.get(), curr.get(), m.get());
            }
        }
    }
    let (max_w, max_h) = (
        seq.general.max_frame_width.get(),
        seq.general.max_frame_height.get(),
    );
    let mfh_stored_dims = mfh_record
        .and_then(|r| r.mfh_frame_size.map(|s| (r.mfh_id.get(), s.width_minus_1 + 1, s.height_minus_1 + 1)))
        .map(|(id, w, h)| {
            if w > max_w || h > max_h {
                emit_err!(report, off, "frame-header/mfh-frame-size-exceeds-sequence-max", "6.17.2"; "the referenced multi-frame header (cur_mfh_id {id}) stores FrameWidth={w}, FrameHeight={h}, exceeding active sequence maximum {max_w}x{max_h}");
            }
            (w, h)
        });
    allocations.check_frame(parsed.ok(), seq, obu, report);
    let core = match parsed {
        Ok(core) => core,
        Err(Error::InvalidTileParams { kind, .. }) => {
            let rule = match kind {
                TileParamsErrorKind::TileColsOutOfRange => "frame-header/tile-cols-out-of-range",
                TileParamsErrorKind::TileRowsOutOfRange => "frame-header/tile-rows-out-of-range",
            };
            report.err(rule, "6.17.7.2", off, kind.to_string());
            return (None, 0);
        }
        Err(_) => return (None, 0),
    };
    if core.status.is_truncated_in_modeled_region() {
        emit_err!(report, off, "frame-header/truncated-frame-header", "6.2.1"; "the OBU payload ends inside the frame header before mandatory frame_header_info() syntax (§5.18.2) could be read (parse stopped: {}); the §6.2.1 OBU payload must contain every mandatory frame-header syntax element", core.status.label());
    }
    if let Some(msg) = core
        .sef_trailing_bits
        .and_then(splot_core::headers::frame::SefTrailingBits::violation_message)
    {
        emit_err!(report, off, "frame-header/sef-trailing-bits-invalid", "6.2.3"; "the show-existing-frame OBU payload's §5.2.3 trailing_bits() is malformed: {msg}");
    }
    if let (Some(idx), Some(inter)) = (core.bridge_frame_ref_idx, seq.inter.as_ref())
        && idx >= u32::from(inter.num_ref_frames)
    {
        emit_err!(report, off, "frame-header/bridge-ref-index-out-of-range", "6.17.2"; "bridge_frame_ref_idx {idx} must be less than NumRefFrames {}", inter.num_ref_frames);
    }
    if let Some(inter) = core.inter.as_ref() {
        if let Some(ntr) = inter.num_total_refs {
            if let Some(si) = seq.inter.as_ref() {
                const REFS_PER_FRAME: u32 = 7;
                let active = REFS_PER_FRAME.min(u32::from(si.num_ref_frames));
                if ntr > active {
                    emit_err!(report, off, "frame-header/num-total-refs-out-of-range", "6.17.2"; "num_total_refs {ntr} must be <= ActiveNumRefFrames {active} = Min({REFS_PER_FRAME}, NumRefFrames {})", si.num_ref_frames);
                }
            }
            if inter.signal_primary_ref_frame == Some(true)
                && let Some(prf) = inter.primary_ref_frame
                && prf != PRIMARY_REF_NONE
                && u32::from(prf) >= ntr
            {
                emit_err!(report, off, "frame-header/primary-ref-frame-out-of-range", "6.17.2"; "primary_ref_frame {prf} is neither PRIMARY_REF_NONE ({PRIMARY_REF_NONE}) nor < NumTotalRefs ({ntr})");
            }
        }
        if inter.use_bru == Some(true) {
            if let (Some(bru), Some(ntr)) = (inter.bru_ref, inter.num_total_refs)
                && bru >= ntr
            {
                emit_err!(report, off, "frame-header/bru-ref-out-of-range", "6.17.2"; "bru_ref {bru} must be < NumTotalRefs ({ntr}) when use_bru == 1");
            }
            if core.immediate_output_frame == Some(false) {
                emit_err!(report, off, "frame-header/bru-without-immediate-output", "6.17.2"; "use_bru == 1 requires immediate_output_frame == 1");
            }
        }
        if inter.has_invalid_ref_frame_idx {
            emit_err!(report, off, "frame-header/ref-frame-idx-invalid-slot", "6.17.2"; "a ref_frame_idx[i] names an invalid or out-of-range reference slot");
        }
    }
    let derived_mfh = core.frame_size_override_flag == Some(false)
        && !core.cur_mfh_id.is_zero()
        && mfh_stored_dims.is_some();
    if !derived_mfh
        && let Some(s) = core.frame_size
        && (s.width > max_w || s.height > max_h)
    {
        emit_err!(report, off, "frame-header/frame-size-exceeds-sequence-max", "6.17.4.1"; "frame_header_info() derives FrameWidth={}, FrameHeight={}, which exceeds the active sequence maximum {max_w}x{max_h}", s.width, s.height);
    }
    if core.forbidden_ref_long_term_id {
        emit_err!(report, off, "frame-header/ref-long-term-id-reserved", "6.17.2"; "a ref_long_term_id[i] equals the reserved (1 << long_term_frame_id_bits) - 1");
    }
    if core.immediate_output_frame == Some(false) && core.refresh_frame_flags == Some(0) {
        emit_err!(report, off, "frame-header/refresh-frame-flags-zero-on-deferred-output", "6.17.2"; "immediate_output_frame == 0 requires refresh_frame_flags to be nonzero");
    }
    if seq.general.still_picture
        && (matches!(core.frame_type, Some(ft) if ft != FrameType::Key)
            || core.immediate_output_frame == Some(false))
    {
        emit_err!(report, off, "frame-header/still-picture-requires-key-frame", "6.17.2"; "a still_picture sequence requires a KEY_FRAME with immediate_output_frame == 1");
    }
    if let Some(ti) = core.tile_info.as_ref() {
        frame_tile_info_checks(ti, obu, report);
        if ty.is_tile_group()
            && core.status == FrameHeaderParseStatus::IntraHeaderComplete
            && core.frame_is_intra == Some(true)
        {
            tile_group_structure_checks(
                obu,
                reader,
                TileGroupLayout::from(ti),
                ti.tile_size_bytes,
                true,
                report,
            );
        }
    }
    let qm_mask = core.setup_qm_params.as_ref().map_or(0, |qm| {
        frame_qm_reference_checks(qm, seq, &layer_state.qm, options, obu, report)
    });
    if let Some(ccso) = core.ccso_params.as_ref() {
        frame_ccso_params_checks(ccso, obu, report);
    }
    let fg_slot = core
        .sef_film_grain
        .as_ref()
        .or_else(|| core.intra_tail.as_ref().map(|t| &t.film_grain))
        .and_then(|fg| {
            frame_film_grain_reference_checks(
                *fg,
                &layer_state.film_grain,
                seq,
                options,
                obu,
                report,
            )
        });
    if let (Some(nref), Some(refresh)) = (
        seq.inter.as_ref().map(|i| u32::from(i.num_ref_frames)),
        core.refresh_frame_flags,
    ) && let Some(all_plus_1) = 1u32.checked_shl(nref)
    {
        if refresh >= all_plus_1 {
            emit_err!(report, off, "frame-header/frame-to-refresh-out-of-range", "6.17.2"; "refresh_frame_flags {refresh:#x} sets a reference slot at or beyond NumRefFrames {nref} (frame_to_refresh must be less than NumRefFrames)");
        }
        if core.frame_type == Some(FrameType::IntraOnly) && nref > 1 && refresh == all_plus_1 - 1 {
            emit_err!(report, off, "frame-header/intra-only-refresh-all-slots", "6.17.2"; "an INTRA_ONLY_FRAME with NumRefFrames {nref} must not set refresh_frame_flags to all slots");
        }
    }
    (fg_slot, qm_mask)
}

#[derive(Debug, Clone)]
pub(super) struct FrameHeaderCopyRecord {
    active: bool,
    pub(super) header_bits: RecordedFrameHeaderBits,
    layout: TileGroupLayout,
    pub(super) tile_size_bytes: Option<u32>,
}

pub(super) fn check_frame_header_copy(
    obu: &ObuEnvelope<'_>,
    recorded: &FrameHeaderCopyRecord,
    report: &mut ValidationReport,
) {
    let mut reader = BitReader::new(obu.payload, obu.payload_offset());
    if reader.read_bit().ok() != Some(0) {
        return;
    }
    let Ok(present) = reader.read_bit() else {
        return;
    };
    if present == 0 {
        tile_group_structure_checks(
            obu,
            &mut reader,
            recorded.layout,
            recorded.tile_size_bytes,
            false,
            report,
        );
        return;
    }
    let (start_byte, start_bit) = (reader.byte_offset(), u64::from(reader.bit_offset().get()));
    let outcome = parse_frame_header_copy(&mut reader, &recorded.header_bits);
    let num_bits = recorded.header_bits.num_frame_header_bits();
    match outcome {
        FrameHeaderCopyOutcome::Mismatch { mismatch_bit } => {
            let abs = start_bit.saturating_add(mismatch_bit);
            let m_byte = start_byte.saturating_add(abs / 8);
            let m_bit = BitOffset::try_new((abs % 8) as u8).unwrap_or(BitOffset::from_bits(0));
            report.err_bit(
                "frame-header/copy-bits-mismatch",
                "6.17.1",
                m_byte,
                m_bit,
                format_args!("frame_header_copy() differs from the first tile group's frame header: header_bit[{mismatch_bit}] is not equal to the bit at offset {mismatch_bit} of the first frame header (NumFrameHeaderBits == {num_bits}); the differing bit is at byte {m_byte}, bit {m_bit} (MSB-first) of the OBU payload"),
            );
        }
        FrameHeaderCopyOutcome::Truncated { available_bits } => {
            emit_err!(report, obu.offset, "frame-header/copy-bits-truncated", "6.2.1"; "the OBU payload ends inside frame_header_copy() after {available_bits} of {num_bits} header_bit f(1) reads; frame_header( isFirst == 0 ) must contain exactly NumFrameHeaderBits copied bits (§ 5.18.1), read from the § 6.2.1 OBU payload");
        }
        _ => {}
    }
    if matches!(
        outcome,
        FrameHeaderCopyOutcome::Matches | FrameHeaderCopyOutcome::Mismatch { .. }
    ) {
        let mut sr = BitReader::new(obu.payload, obu.payload_offset());
        if sr.skip_bits(2u64.saturating_add(num_bits)).is_ok() {
            tile_group_structure_checks(
                obu,
                &mut sr,
                recorded.layout,
                recorded.tile_size_bytes,
                false,
                report,
            );
        }
    }
}

impl ValidatorContext {
    pub(super) fn observe_frame_header_copy(
        &mut self,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
        boundary: Option<FrameBoundary>,
        report: &mut ValidationReport,
    ) {
        let Some(boundary) = boundary else {
            return;
        };
        let xlayer = obu.header.extended_layer_id;
        let (x, m, t) = (
            usize::from(xlayer.get()),
            usize::from(obu.header.embedded_layer_id.get()),
            usize::from(obu.header.temporal_layer_id.get()),
        );
        let is_tg = obu.header.obu_type.is_tile_group();
        match boundary {
            FrameBoundary::OpensNewUnit | FrameBoundary::Ambiguous => {
                if let Some(layer) = self.frame_header_copy_record[x].as_deref_mut()
                    && let Some(slot) = layer[m][t].as_mut()
                {
                    slot.active = false;
                }
                if boundary == FrameBoundary::OpensNewUnit && is_tg {
                    let layer = self.frame_header_copy_record[x].get_or_insert_default();
                    if Self::record_first_frame_header_into(&mut layer[m][t], obu, core) {
                        self.frame_header_copy_xlayers.insert(xlayer);
                    }
                }
            }
            FrameBoundary::ContinuesUnit => {
                if is_tg
                    && let Some(rec) = self.frame_header_copy_record[x]
                        .as_deref()
                        .and_then(|l| l[m][t].as_ref())
                        .filter(|r| r.active)
                {
                    check_frame_header_copy(obu, rec, report);
                }
            }
        }
    }

    pub(super) fn clear_frame_header_copy_records(&mut self) {
        for xlayer in self.frame_header_copy_xlayers.iter() {
            if let Some(layer) =
                self.frame_header_copy_record[usize::from(xlayer.get())].as_deref_mut()
            {
                for slot in layer.iter_mut().flatten().flatten() {
                    slot.active = false;
                }
            }
        }
        self.frame_header_copy_xlayers.clear();
    }

    fn record_first_frame_header_into(
        slot: &mut Option<FrameHeaderCopyRecord>,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
    ) -> bool {
        let Some(core) = core.filter(|c| c.status == FrameHeaderParseStatus::IntraHeaderComplete)
        else {
            return false;
        };
        let Some(tile_info) = core.tile_info.as_ref() else {
            return false;
        };
        let mut reader = BitReader::new(obu.payload, obu.payload_offset());
        if reader.read_bit().ok() != Some(1) {
            return false;
        }
        let (layout, tile_size_bytes) =
            (TileGroupLayout::from(tile_info), tile_info.tile_size_bytes);
        if let Some(existing) = slot.as_mut() {
            if existing
                .header_bits
                .record_into(&mut reader, core.consumed_bits)
                .is_err()
            {
                existing.active = false;
                return false;
            }
            existing.layout = layout;
            existing.tile_size_bytes = tile_size_bytes;
            existing.active = true;
        } else {
            let Ok(header_bits) = RecordedFrameHeaderBits::record(&mut reader, core.consumed_bits)
            else {
                return false;
            };
            *slot = Some(FrameHeaderCopyRecord {
                active: true,
                header_bits,
                layout,
                tile_size_bytes,
            });
        }
        true
    }
}

pub(super) fn is_frame_bearing(obu_type: ObuType) -> bool {
    obu_type.is_tile_group()
        || obu_type.is_sef()
        || obu_type.is_tip_frame()
        || obu_type == ObuType::BridgeFrame
}
