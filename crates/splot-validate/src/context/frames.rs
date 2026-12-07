// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header validation checks.

use super::*;

#[derive(Default)]
pub(super) struct ObservedFrame {
    pub(super) is_first_tile_group: Option<bool>,
    pub(super) core: Option<FrameHeaderCore>,
}

pub(super) fn frame_header_unavailable_mfh(cur_mfh_id: MfhId, obu: &ObuEnvelope<'_>) -> Diagnostic {
    Diagnostic::error(
        "hls/unavailable-multi-frame-header",
        format!(
            "frame header references cur_mfh_id {}, but no multi-frame header with that id is available in-band (external HLS is disabled)",
            cur_mfh_id.get()
        ),
    )
    .with_spec_section("7.3.8.7")
    .with_byte_offset(obu.offset)
}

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
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) -> ObservedFrame {
        if !is_frame_bearing(obu.header.obu_type) {
            return ObservedFrame::default();
        }
        let is_first_tile_group = Self::frame_is_first_tile_group(obu);
        let first_picture_in_tu = self.first_picture_in_tu(obu.header.extended_layer_id);
        self.frames_seen_in_tu.insert(obu.header.extended_layer_id);
        let Some(prefix) = parse_frame_prefix(obu, first_picture_in_tu) else {
            return ObservedFrame {
                is_first_tile_group,
                core: None,
            };
        };
        let resolved = self.resolve_frame_header_reference(&prefix, obu, options, report);
        self.note_frame_rap_references(&prefix, resolved, obu.header.extended_layer_id, obu.offset);
        let Some(seq_id) = resolved else {
            self.apply_qm_reset_for_frame(obu, first_picture_in_tu, None, None);
            return ObservedFrame {
                is_first_tile_group,
                core: None,
            };
        };
        let xlayer = obu.header.extended_layer_id;
        if prefix.is_key_frame && !xlayer.is_global() {
            self.activate_global_lcr_reference(xlayer, seq_id);
        }
        let x_idx = usize::from(xlayer.get());
        let prior_seq = self.active_sequence_by_xlayer[x_idx];
        let prior_frame_confirmed = self.frame_confirmed_xlayers.contains(xlayer);
        let prior_activation_cvs =
            prior_frame_confirmed.then_some(self.frame_confirmed_activation_cvs[x_idx]);
        self.check_single_active_sequence_header(
            obu,
            seq_id,
            prior_seq,
            prior_frame_confirmed,
            prior_activation_cvs,
            options,
            report,
        );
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
        if previous != Some(seq_id) || newly_confirmed {
            self.on_sequence_activation(xlayer, obu.offset, options, report);
        } else if obu.header.obu_type == ObuType::ClosedLoopKey {
            self.note_annex_a_iop_activation(xlayer, obu.offset, options);
        }
        let is_clk = obu.header.obu_type == ObuType::ClosedLoopKey;
        if (previous != Some(seq_id) || newly_confirmed || is_clk)
            && !external_declares_sequence_header(options)
        {
            self.retroactive_distinct_mlayer_check(xlayer, obu.offset.saturating_add(1), report);
        }
        self.check_monotonic_output_order_agreement(xlayer, obu.offset, options, report);
        self.check_seq_buffer_delay_sum(obu.header.extended_layer_id, obu.offset, options, report);
        let prelim_role = Self::prelim_seg_role_for_frame(obu.header.obu_type, is_first_tile_group);
        if self.frame_unit.commits_pending_ref_update(obu, prelim_role) {
            self.commit_pending_ref_update();
            self.reference_state.prepare_for_frame(
                obu.header.extended_layer_id,
                obu.header.obu_type,
                first_picture_in_tu,
            );
        }
        let mut reader = BitReader::new(obu.payload, obu.payload_offset());
        let parsed_core = if let Some(active_sequence) = self.hls.sequence_header(xlayer, seq_id) {
            let mfh_record = self.hls.frame_mfh_record(xlayer, prefix.cur_mfh_id, seq_id);
            let reference_buffer = self.reference_state.known_for(xlayer);
            Some(parse_frame_core(
                &mut reader,
                obu.header,
                first_picture_in_tu,
                active_sequence,
                mfh_record,
                reference_buffer,
            ))
        } else {
            None
        };
        let verified_core_matches = parsed_core
            .as_ref()
            .and_then(|res| res.as_ref().ok().and_then(Option::as_ref))
            .is_some_and(|core| {
                let referenced = if core.cur_mfh_id.is_zero() {
                    core.referenced_sequence_header_id
                } else {
                    self.hls
                        .frame_mfh_record(xlayer, prefix.cur_mfh_id, seq_id)
                        .map(|record| record.mfh_seq_header_id)
                };
                referenced == Some(seq_id)
            });
        let core_for_qm = if verified_core_matches {
            parsed_core
                .as_ref()
                .and_then(|res| res.as_ref().ok().and_then(Option::as_ref))
        } else {
            None
        };
        self.apply_qm_reset_for_frame(obu, first_picture_in_tu, Some(seq_id), core_for_qm);
        let mut rap_refs = FrameRapReferences::default();
        if let Some(parsed) = parsed_core.as_ref()
            && let Some(state) = self.hls.layer(xlayer)
            && let Some(stored) = &state.sequences[usize::from(seq_id.get())]
        {
            let mfh_record = self.hls.frame_mfh_record(xlayer, prefix.cur_mfh_id, seq_id);
            rap_refs = frame_header_core_checks(
                obu,
                parsed.as_ref().map(Option::as_ref),
                &mut reader,
                &stored.header,
                mfh_record,
                FrameCheckState {
                    allocations: &mut self.frame_allocations,
                    qm: &state.qm,
                    film_grain: &state.film_grain,
                },
                options,
                report,
            );
        }
        if let Some(slot) = rap_refs.film_grain_slot {
            self.note_rap_reference(RapHlsKey::FilmGrain { xlayer, slot }, xlayer, obu.offset);
        }
        let mut qm_mask = rap_refs.qm_levels_mask;
        while qm_mask != 0 {
            let level = qm_mask.trailing_zeros() as u8;
            qm_mask &= qm_mask - 1;
            self.note_rap_reference(RapHlsKey::QmLevel { xlayer, level }, xlayer, obu.offset);
        }
        let core = if verified_core_matches {
            parsed_core.and_then(|res| res.ok().flatten())
        } else {
            None
        };
        ObservedFrame {
            is_first_tile_group,
            core,
        }
    }

    #[expect(clippy::too_many_arguments)]
    #[expect(clippy::option_option)]
    pub(super) fn check_single_active_sequence_header(
        &self,
        obu: &ObuEnvelope<'_>,
        new_seq: SequenceHeaderId,
        prior_seq: Option<SequenceHeaderId>,
        prior_frame_confirmed: bool,
        prior_activation_cvs: Option<Option<u64>>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options) {
            return;
        }
        let xlayer = obu.header.extended_layer_id;
        let (Some(prior_seq), true, Some(prior_epoch)) =
            (prior_seq, prior_frame_confirmed, prior_activation_cvs)
        else {
            return;
        };
        if prior_seq == new_seq {
            return;
        }
        if prior_epoch != self.cvs.cvs_epoch(xlayer) {
            return;
        }
        report.err(
            "hls/multiple-active-sequence-headers",
            "7.3.6",
            obu.offset,
            format!(
                "obu_xlayer_id {} activates sequence header {} while sequence header {} is still active for the same coded video sequence; only one sequence header may remain active until a CLK starts a new coded video sequence",
                xlayer.get(),
                new_seq.get(),
                prior_seq.get()
            ),
        );
    }
    pub(super) fn resolve_frame_header_reference(
        &self,
        prefix: &FrameHeaderPrefix,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) -> Option<SequenceHeaderId> {
        if prefix.cur_mfh_id.is_zero() {
            let raw = prefix.seq_header_id_in_frame_header?;
            if raw >= MAX_SEQ_NUM {
                report.err(
                    "frame-header/seq-header-id-out-of-range",
                    "6.17",
                    obu.offset,
                    format!(
                        "seq_header_id_in_frame_header {raw} must be less than MAX_SEQ_NUM ({MAX_SEQ_NUM})"
                    ),
                );
                return None;
            }
            self.resolve_referenced_sequence_header(raw, obu, options, report)
        } else {
            let cur = prefix.cur_mfh_id;
            if !cur.in_range() {
                report.err(
                    "frame-header/cur-mfh-id-out-of-range",
                    "6.17",
                    obu.offset,
                    format!(
                        "cur_mfh_id {} must be less than MAX_MFH_NUM ({MAX_MFH_NUM})",
                        cur.get()
                    ),
                );
                return None;
            }
            let Some(record) = self
                .hls
                .multi_frame_header(obu.header.extended_layer_id, cur)
            else {
                // TODO(spec: AV2-7.3.8-HLS-AVAILABILITY): let options declare external MFHs.
                if !options.has_external_hls() {
                    report.push(frame_header_unavailable_mfh(cur, obu));
                }
                return None;
            };
            let mfh_mlayer_id = record.mfh_mlayer_id;
            let mfh_tlayer_id = record.mfh_tlayer_id;
            let seq_raw = u32::from(record.mfh_seq_header_id.get());
            let resolved = self.resolve_referenced_sequence_header(seq_raw, obu, options, report);
            if let Some(seq_id) = resolved
                && let Some(header) = self
                    .hls
                    .sequence_header(obu.header.extended_layer_id, seq_id)
            {
                let general = header.general;
                let frame_mlayer = obu.header.embedded_layer_id;
                let frame_tlayer = obu.header.temporal_layer_id;
                if !general
                    .mlayer_dependency_map
                    .depends_on(frame_mlayer, mfh_mlayer_id)
                {
                    report.err(
                        "frame-header/mfh-mlayer-dependency-missing",
                        "7.3.8.7",
                        obu.offset,
                        format!(
                            "frame header at obu_mlayer_id {} references multi-frame header {} recorded at obu_mlayer_id {}, but the loaded sequence header {}'s MLayerDependencyMap[{}][{}] is 0 (§ 6.17.2)",
                            frame_mlayer.get(),
                            cur.get(),
                            mfh_mlayer_id.get(),
                            seq_id.get(),
                            frame_mlayer.get(),
                            mfh_mlayer_id.get(),
                        ),
                    );
                }
                if !general.tlayer_dependency_map.depends_on(
                    frame_mlayer,
                    frame_tlayer,
                    mfh_tlayer_id,
                ) {
                    report.err(
                        "frame-header/mfh-tlayer-dependency-missing",
                        "7.3.8.7",
                        obu.offset,
                        format!(
                            "frame header at obu_tlayer_id {} references multi-frame header {} recorded at obu_tlayer_id {}, but the loaded sequence header {}'s TLayerDependencyMap[{}][{}][{}] is 0 (§ 6.17.2)",
                            frame_tlayer.get(),
                            cur.get(),
                            mfh_tlayer_id.get(),
                            seq_id.get(),
                            frame_mlayer.get(),
                            frame_tlayer.get(),
                            mfh_tlayer_id.get(),
                        ),
                    );
                }
            }
            resolved
        }
    }
    pub(super) fn resolve_referenced_sequence_header(
        &self,
        seq_header_id: u32,
        obu: &ObuEnvelope<'_>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) -> Option<SequenceHeaderId> {
        match self
            .hls
            .resolve_sequence_header(obu.header.extended_layer_id, seq_header_id, options)
        {
            HlsResolution::Parsed => SequenceHeaderId::try_new(seq_header_id),
            HlsResolution::ExternalDeclaration => None,
            HlsResolution::Unavailable => {
                let external_note = if matches!(options.external_hls, ExternalHlsMode::Disabled) {
                    " (external HLS is disabled)"
                } else {
                    " in-band or through the supplied external HLS"
                };
                report.err(
                    "hls/unavailable-sequence-header",
                    "7.3.8.6",
                    obu.offset,
                    format!(
                        "frame header references sequence header {seq_header_id}, but no sequence header with that id is available{external_note}"
                    ),
                );
                if matches!(options.external_hls, ExternalHlsMode::Disabled) {
                    report.push(external_hls_disabled_advisory(seq_header_id, obu));
                }
                None
            }
        }
    }
}

pub(super) struct FrameCheckState<'a> {
    pub(super) allocations: &'a mut FrameAllocations,
    pub(super) qm: &'a QuantizerMatrixState,
    pub(super) film_grain: &'a FilmGrainState,
}

#[derive(Default)]
pub(super) struct FrameRapReferences {
    pub(super) film_grain_slot: Option<u8>,
    pub(super) qm_levels_mask: u16,
}

#[expect(clippy::too_many_arguments)]
pub(super) fn frame_header_core_checks(
    obu: &ObuEnvelope<'_>,
    parsed: Result<Option<&FrameHeaderCore>, &Error>,
    reader: &mut BitReader<'_>,
    active_sequence: &SequenceHeader,
    mfh_record: Option<&MultiFrameHeaderRecord>,
    state: FrameCheckState<'_>,
    options: &ValidationOptions,
    report: &mut ValidationReport,
) -> FrameRapReferences {
    const PRIMARY_REF_NONE: u8 = 7;
    let FrameCheckState {
        allocations,
        qm: qm_state,
        film_grain: film_grain_state,
    } = state;
    let off = obu.offset;
    if obu.header.obu_type == ObuType::RasFrame
        && active_sequence
            .inter
            .as_ref()
            .is_some_and(|i| i.long_term_frame_id_bits == 0)
    {
        report.err("frame-header/ras-requires-long-term-frame-id-bits", "6.4.6", off, "OBU_RAS_FRAME is present, but the active sequence header has long_term_frame_id_bits == 0");
    }
    if matches!(obu.header.obu_type, ObuType::Switch | ObuType::RasFrame) {
        let curr = obu.header.embedded_layer_id;
        let map = &active_sequence.general.mlayer_dependency_map;
        for raw_m in 0..MAX_NUM_MLAYERS {
            let m = EmbeddedLayerId::from_bits(raw_m as u8);
            if m != curr && map.depends_on(curr, m) {
                report.err(
                    "frame-header/switch-or-ras-mlayer-dependency-not-self-contained",
                    "6.4.1",
                    off,
                    format!("{} with obu_mlayer_id {} has MLayerDependencyMap[{}][{}] != 0 in the active sequence header, but a SWITCH / RAS frame must not depend on any other embedded layer", obu.header.obu_type.spec_name(), curr.get(), curr.get(), m.get()),
                );
            }
        }
    }
    let (max_w, max_h) = (
        active_sequence.general.max_frame_width.get(),
        active_sequence.general.max_frame_height.get(),
    );
    let mfh_stored_dims = mfh_record.and_then(|r| r.mfh_frame_size.map(|s| (r.mfh_id.get(), s.width_minus_1 + 1, s.height_minus_1 + 1))).map(|(id, w, h)| {
        if w > max_w || h > max_h {
            report.err("frame-header/mfh-frame-size-exceeds-sequence-max", "6.17.2", off, format!("the referenced multi-frame header (cur_mfh_id {id}) stores FrameWidth={w}, FrameHeight={h}, exceeding active sequence maximum {max_w}x{max_h}"));
        }
        (w, h)
    });
    allocations.check_frame(parsed.ok().flatten(), active_sequence, obu, report);
    let core = match parsed {
        Ok(Some(core)) => core,
        Err(Error::InvalidTileParams { kind, .. }) => {
            let rule = match kind {
                TileParamsErrorKind::TileColsOutOfRange => "frame-header/tile-cols-out-of-range",
                TileParamsErrorKind::TileRowsOutOfRange => "frame-header/tile-rows-out-of-range",
            };
            report.err(rule, "6.17.7.2", off, kind.to_string());
            return FrameRapReferences::default();
        }
        Ok(None) | Err(_) => return FrameRapReferences::default(),
    };
    if core.status.is_truncated_in_modeled_region() {
        report.err("frame-header/truncated-frame-header", "6.2.1", off, format!("the OBU payload ends inside the frame header before mandatory frame_header_info() syntax (§5.18.2) could be read (parse stopped: {}); the §6.2.1 OBU payload must contain every mandatory frame-header syntax element", core.status.label()));
    }
    if let Some(msg) = core
        .sef_trailing_bits
        .and_then(splot_core::headers::frame::SefTrailingBits::violation_message)
    {
        report.err(
            "frame-header/sef-trailing-bits-invalid",
            "6.2.3",
            off,
            format!(
                "the show-existing-frame OBU payload's §5.2.3 trailing_bits() is malformed: {msg}"
            ),
        );
    }
    if let (Some(idx), Some(inter)) = (core.bridge_frame_ref_idx, active_sequence.inter.as_ref())
        && idx >= u32::from(inter.num_ref_frames)
    {
        report.err(
            "frame-header/bridge-ref-index-out-of-range",
            "6.17.2",
            off,
            format!(
                "bridge_frame_ref_idx {idx} must be less than NumRefFrames {}",
                inter.num_ref_frames
            ),
        );
    }
    if let Some(inter) = core.inter.as_ref() {
        if let Some(ntr) = inter.num_total_refs {
            if let Some(si) = active_sequence.inter.as_ref() {
                const REFS_PER_FRAME: u32 = 7;
                let active = REFS_PER_FRAME.min(u32::from(si.num_ref_frames));
                if ntr > active {
                    report.err("frame-header/num-total-refs-out-of-range", "6.17.2", off, format!("num_total_refs {ntr} must be <= ActiveNumRefFrames {active} = Min({REFS_PER_FRAME}, NumRefFrames {})", si.num_ref_frames));
                }
            }
            if inter.signal_primary_ref_frame == Some(true)
                && let Some(prf) = inter.primary_ref_frame
                && prf != PRIMARY_REF_NONE
                && u32::from(prf) >= ntr
            {
                report.err("frame-header/primary-ref-frame-out-of-range", "6.17.2", off, format!("primary_ref_frame {prf} is neither PRIMARY_REF_NONE ({PRIMARY_REF_NONE}) nor < NumTotalRefs ({ntr})"));
            }
        }
        if inter.use_bru == Some(true) {
            if let (Some(bru), Some(ntr)) = (inter.bru_ref, inter.num_total_refs)
                && bru >= ntr
            {
                report.err(
                    "frame-header/bru-ref-out-of-range",
                    "6.17.2",
                    off,
                    format!("bru_ref {bru} must be < NumTotalRefs ({ntr}) when use_bru == 1"),
                );
            }
            if core.immediate_output_frame == Some(false) {
                report.err(
                    "frame-header/bru-without-immediate-output",
                    "6.17.2",
                    off,
                    "use_bru == 1 requires immediate_output_frame == 1",
                );
            }
        }
        if inter.has_invalid_ref_frame_idx {
            report.err(
                "frame-header/ref-frame-idx-invalid-slot",
                "6.17.2",
                off,
                "a ref_frame_idx[i] names an invalid or out-of-range reference slot",
            );
        }
    }
    let derived_mfh = core.frame_size_override_flag == Some(false)
        && !core.cur_mfh_id.is_zero()
        && mfh_stored_dims.is_some();
    if !derived_mfh
        && let Some(s) = core.frame_size
        && (s.width > max_w || s.height > max_h)
    {
        report.err("frame-header/frame-size-exceeds-sequence-max", "6.17.4.1", off, format!("frame_header_info() derives FrameWidth={}, FrameHeight={}, which exceeds the active sequence maximum {max_w}x{max_h}", s.width, s.height));
    }
    if core.forbidden_ref_long_term_id {
        report.err(
            "frame-header/ref-long-term-id-reserved",
            "6.17.2",
            off,
            "a ref_long_term_id[i] equals the reserved (1 << long_term_frame_id_bits) - 1",
        );
    }
    if core.immediate_output_frame == Some(false) && core.refresh_frame_flags == Some(0) {
        report.err(
            "frame-header/refresh-frame-flags-zero-on-deferred-output",
            "6.17.2",
            off,
            "immediate_output_frame == 0 requires refresh_frame_flags to be nonzero",
        );
    }
    if active_sequence.general.still_picture
        && (matches!(core.frame_type, Some(ft) if ft != FrameType::Key)
            || core.immediate_output_frame == Some(false))
    {
        report.err(
            "frame-header/still-picture-requires-key-frame",
            "6.17.2",
            off,
            "a still_picture sequence requires a KEY_FRAME with immediate_output_frame == 1",
        );
    }
    if let Some(ti) = core.tile_info.as_ref() {
        frame_tile_info_checks(ti, obu, report);
        if obu.header.obu_type.is_tile_group()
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
    let qm_levels_mask = core.setup_qm_params.as_ref().map_or(0, |qm| {
        frame_qm_reference_checks(qm, active_sequence, qm_state, options, obu, report)
    });
    if let Some(ccso) = core.ccso_params.as_ref() {
        frame_ccso_params_checks(ccso, obu, report);
    }
    let film_grain_slot = core
        .sef_film_grain
        .as_ref()
        .or_else(|| core.intra_tail.as_ref().map(|t| &t.film_grain))
        .and_then(|fg| {
            frame_film_grain_reference_checks(
                *fg,
                film_grain_state,
                active_sequence,
                options,
                obu,
                report,
            )
        });
    let rap_refs = FrameRapReferences {
        film_grain_slot,
        qm_levels_mask,
    };
    let (Some(nref), Some(refresh)) = (
        active_sequence
            .inter
            .as_ref()
            .map(|i| u32::from(i.num_ref_frames)),
        core.refresh_frame_flags,
    ) else {
        return rap_refs;
    };
    let Some(all_plus_1) = 1u32.checked_shl(nref) else {
        return rap_refs;
    };
    if refresh >= all_plus_1 {
        report.err("frame-header/frame-to-refresh-out-of-range", "6.17.2", off, format!("refresh_frame_flags {refresh:#x} sets a reference slot at or beyond NumRefFrames {nref} (frame_to_refresh must be less than NumRefFrames)"));
    }
    if core.frame_type == Some(FrameType::IntraOnly) && nref > 1 && refresh == all_plus_1 - 1 {
        report.err("frame-header/intra-only-refresh-all-slots", "6.17.2", off, format!("an INTRA_ONLY_FRAME with NumRefFrames {nref} must not set refresh_frame_flags to all slots"));
    }
    rap_refs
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
    let Ok(is_first) = reader.read_bit() else {
        return;
    };
    if is_first != 0 {
        return;
    }
    let Ok(frame_header_present) = reader.read_bit() else {
        return;
    };
    if frame_header_present == 0 {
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
    let start_byte = reader.byte_offset();
    let start_bit = u64::from(reader.bit_offset().get());
    let copy_outcome = parse_frame_header_copy(&mut reader, &recorded.header_bits);
    #[expect(clippy::match_same_arms)]
    match copy_outcome {
        FrameHeaderCopyOutcome::Matches => {}
        FrameHeaderCopyOutcome::Mismatch { mismatch_bit } => {
            let absolute_bit = start_bit.saturating_add(mismatch_bit);
            let mismatch_byte = start_byte.saturating_add(absolute_bit / 8);
            let mismatch_bit_in_byte =
                BitOffset::try_new((absolute_bit % 8) as u8).unwrap_or(BitOffset::from_bits(0));
            report.push(
                Diagnostic::error(
                    "frame-header/copy-bits-mismatch",
                    format!(
                        "frame_header_copy() differs from the first tile group's frame header: header_bit[{mismatch_bit}] is not equal to the bit at offset {mismatch_bit} of the first frame header (NumFrameHeaderBits == {}); the differing bit is at byte {mismatch_byte}, bit {mismatch_bit_in_byte} (MSB-first) of the OBU payload",
                        recorded.header_bits.num_frame_header_bits()
                    ),
                )
                .with_spec_section("6.17.1")
                .with_byte_offset(mismatch_byte)
                .with_bit_offset(mismatch_bit_in_byte),
            );
        }
        FrameHeaderCopyOutcome::Truncated { available_bits } => {
            report.err(
                "frame-header/copy-bits-truncated",
                "6.2.1",
                obu.offset,
                format!(
                    "the OBU payload ends inside frame_header_copy() after {available_bits} of {} header_bit f(1) reads; frame_header( isFirst == 0 ) must contain exactly NumFrameHeaderBits copied bits (§ 5.18.1), read from the § 6.2.1 OBU payload",
                    recorded.header_bits.num_frame_header_bits()
                ),
            );
        }
        _ => {}
    }
    if matches!(
        copy_outcome,
        FrameHeaderCopyOutcome::Matches | FrameHeaderCopyOutcome::Mismatch { .. }
    ) {
        let structure_start_bit = 2u64.saturating_add(recorded.header_bits.num_frame_header_bits());
        let mut structure_reader = BitReader::new(obu.payload, obu.payload_offset());
        if skip_bits(&mut structure_reader, structure_start_bit) {
            tile_group_structure_checks(
                obu,
                &mut structure_reader,
                recorded.layout,
                recorded.tile_size_bytes,
                false,
                report,
            );
        }
    }
}

pub(super) fn skip_bits(reader: &mut BitReader<'_>, bits: u64) -> bool {
    let mut remaining = bits;
    while remaining > 0 {
        let chunk = remaining.min(32) as u32;
        if reader.read_bits(chunk).is_err() {
            return false;
        }
        remaining -= u64::from(chunk);
    }
    true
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
        let x = usize::from(xlayer.get());
        let m = usize::from(obu.header.embedded_layer_id.get());
        let t = usize::from(obu.header.temporal_layer_id.get());
        let is_tile_group = obu.header.obu_type.is_tile_group();
        match boundary {
            FrameBoundary::OpensNewUnit => {
                if let Some(layer) = self.frame_header_copy_record[x].as_deref_mut()
                    && let Some(slot) = layer[m][t].as_mut()
                {
                    slot.active = false;
                }
                if is_tile_group {
                    let layer = self.frame_header_copy_record[x].get_or_insert_default();
                    if Self::record_first_frame_header_into(&mut layer[m][t], obu, core) {
                        self.frame_header_copy_xlayers.insert(xlayer);
                    }
                }
            }
            FrameBoundary::ContinuesUnit => {
                if is_tile_group
                    && let Some(recorded) = self.frame_header_copy_record[x]
                        .as_deref()
                        .and_then(|layer| layer[m][t].as_ref())
                        .filter(|recorded| recorded.active)
                {
                    check_frame_header_copy(obu, recorded, report);
                }
            }
            FrameBoundary::Ambiguous => {
                if let Some(layer) = self.frame_header_copy_record[x].as_deref_mut()
                    && let Some(slot) = layer[m][t].as_mut()
                {
                    slot.active = false;
                }
            }
        }
    }
    pub(super) fn clear_frame_header_copy_records(&mut self) {
        for xlayer in self.frame_header_copy_xlayers.iter() {
            if let Some(layer) =
                self.frame_header_copy_record[usize::from(xlayer.get())].as_deref_mut()
            {
                for row in layer.iter_mut() {
                    for slot in row.iter_mut() {
                        if let Some(record) = slot.as_mut() {
                            record.active = false;
                        }
                    }
                }
            }
        }
        self.frame_header_copy_xlayers.clear();
    }
    pub(super) fn record_first_frame_header_into(
        slot: &mut Option<FrameHeaderCopyRecord>,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
    ) -> bool {
        let Some(core) = core else {
            return false;
        };
        if core.status != FrameHeaderParseStatus::IntraHeaderComplete {
            return false;
        }
        let Some(tile_info) = core.tile_info.as_ref() else {
            return false;
        };
        let mut reader = BitReader::new(obu.payload, obu.payload_offset());
        if reader.read_bit().ok() != Some(1) {
            return false;
        }
        let layout = TileGroupLayout::from(tile_info);
        let tile_size_bytes = tile_info.tile_size_bytes;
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

pub(super) fn frame_leadingness(obu_type: ObuType) -> Leadingness {
    match obu_type {
        ObuType::LeadingTileGroup | ObuType::LeadingSef | ObuType::LeadingTip => {
            Leadingness::Leading
        }
        ObuType::OpenLoopKey
        | ObuType::RegularTileGroup
        | ObuType::RegularTip
        | ObuType::RegularSef
        | ObuType::Switch
        | ObuType::RasFrame
        | ObuType::BridgeFrame => Leadingness::Regular,
        _ => Leadingness::Indeterminate,
    }
}

pub(super) fn parse_frame_prefix(
    obu: &ObuEnvelope<'_>,
    first_picture_in_tu: bool,
) -> Option<FrameHeaderPrefix> {
    let mut reader = BitReader::new(obu.payload, obu.payload_offset());
    if obu.header.obu_type.is_tile_group() {
        parse_tile_group_prefix(&mut reader, obu.header.obu_type, Some(first_picture_in_tu))
            .ok()
            .and_then(|tile_group| tile_group.frame_header)
    } else {
        parse_frame_header_prefix(&mut reader, obu.header.obu_type, Some(first_picture_in_tu)).ok()
    }
}

pub(super) fn parse_frame_core(
    reader: &mut BitReader<'_>,
    header: ObuHeader,
    first_picture_in_tu: bool,
    active_sequence: &SequenceHeader,
    mfh_record: Option<&MultiFrameHeaderRecord>,
    reference_state: Option<&ReferenceHeaderState>,
) -> splot_core::Result<Option<FrameHeaderCore>> {
    let obu_type = header.obu_type;
    if obu_type.is_tile_group() {
        if reader.read_bit()? == 0 {
            return Ok(None);
        }
    } else if !is_frame_bearing(obu_type) {
        return Ok(None);
    }
    let input = FrameHeaderParseInput {
        obu_type,
        obu_mlayer_id: header.embedded_layer_id,
        obu_tlayer_id: header.temporal_layer_id,
        first_picture_in_tu,
        active_sequence: Some(active_sequence),
        mfh_record,
        reference_state,
    };
    parse_frame_header_core(reader, &input).map(Some)
}
