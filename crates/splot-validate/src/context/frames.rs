// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header, tile-group, and reference-frame state checks.

use splot_core::headers::frame::{SavedGlobalMotionOrderHints, SavedGlobalMotionParams};
use splot_core::headers::sequence::MAX_REF_FRAMES;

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
            "frame header references cur_mfh_id {}, but no multi-frame header with that id is \
             available in-band (external HLS is disabled)",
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
        if previous != Some(seq_id) || newly_confirmed || is_clk {
            let external_hls_suppresses = matches!(
                &options.external_hls,
                ExternalHlsMode::Provided(set) if set.declares_any_sequence_header()
            );
            if !external_hls_suppresses {
                let byte_offset = obu.offset.saturating_add(1);
                self.retroactive_distinct_mlayer_check(xlayer, byte_offset, report);
            }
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
                "obu_xlayer_id {} activates sequence header {} while sequence header {} is \
                     still active for the same coded video sequence; only one sequence header \
                     may remain active until a CLK starts a new coded video sequence",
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
                        "seq_header_id_in_frame_header {raw} must be less than MAX_SEQ_NUM \
                         ({MAX_SEQ_NUM})"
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
                if !matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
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
                            "frame header at obu_mlayer_id {} references multi-frame header {} \
                             recorded at obu_mlayer_id {}, but the loaded sequence header {}'s \
                             MLayerDependencyMap[{}][{}] is 0 (§ 6.17.2)",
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
                            "frame header at obu_tlayer_id {} references multi-frame header {} \
                             recorded at obu_tlayer_id {}, but the loaded sequence header {}'s \
                             TLayerDependencyMap[{}][{}][{}] is 0 (§ 6.17.2)",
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
                        "frame header references sequence header {seq_header_id}, but no \
                             sequence header with that id is available{external_note}"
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
    if obu.header.obu_type == ObuType::RasFrame
        && let Some(inter) = active_sequence.inter.as_ref()
        && inter.long_term_frame_id_bits == 0
    {
        report.err(
            "frame-header/ras-requires-long-term-frame-id-bits",
            "6.4.6",
            obu.offset,
            "OBU_RAS_FRAME is present, but the active sequence header has \
             long_term_frame_id_bits == 0"
                .to_owned(),
        );
    }

    if matches!(obu.header.obu_type, ObuType::Switch | ObuType::RasFrame) {
        let curr = obu.header.embedded_layer_id;
        let map = &active_sequence.general.mlayer_dependency_map;
        for raw_m in 0..MAX_NUM_MLAYERS {
            let m = EmbeddedLayerId::from_bits(raw_m as u8);
            if m == curr {
                continue;
            }
            if map.depends_on(curr, m) {
                report.err(
                    "frame-header/switch-or-ras-mlayer-dependency-not-self-contained",
                    "6.4.1",
                    obu.offset,
                    format!(
                        "{} with obu_mlayer_id {} has MLayerDependencyMap[{}][{}] != 0 in the \
                         active sequence header, but a SWITCH / RAS frame must not depend on any \
                         other embedded layer",
                        obu.header.obu_type.spec_name(),
                        curr.get(),
                        curr.get(),
                        m.get()
                    ),
                );
            }
        }
    }

    let max_width = active_sequence.general.max_frame_width.get();
    let max_height = active_sequence.general.max_frame_height.get();

    let mfh_stored_dims = if let Some(record) = mfh_record
        && let Some(mfh_size) = record.mfh_frame_size
    {
        let (mfh_width, mfh_height) = (mfh_size.width_minus_1 + 1, mfh_size.height_minus_1 + 1);
        if mfh_width > max_width || mfh_height > max_height {
            report.err(
                "frame-header/mfh-frame-size-exceeds-sequence-max",
                "6.17.2",
                obu.offset,
                format!(
                    "the referenced multi-frame header (cur_mfh_id {}) stores \
                     FrameWidth={mfh_width}, FrameHeight={mfh_height}, exceeding active sequence \
                     maximum {max_width}x{max_height}",
                    record.mfh_id.get(),
                ),
            );
        }
        Some((mfh_width, mfh_height))
    } else {
        None
    };

    allocations.check_frame(parsed.ok().flatten(), active_sequence, obu, report);
    let core = match parsed {
        Ok(Some(core)) => core,
        Err(Error::InvalidTileParams { kind, .. }) => {
            let rule_id = match kind {
                TileParamsErrorKind::TileColsOutOfRange => "frame-header/tile-cols-out-of-range",
                TileParamsErrorKind::TileRowsOutOfRange => "frame-header/tile-rows-out-of-range",
            };
            report.err(rule_id, "6.17.7.2", obu.offset, kind.to_string());
            return FrameRapReferences::default();
        }
        Ok(None) | Err(_) => return FrameRapReferences::default(),
    };

    if core.status.is_truncated_in_modeled_region() {
        report.err(
            "frame-header/truncated-frame-header",
            "6.2.1",
            obu.offset,
            format!(
                "the OBU payload ends inside the frame header before mandatory \
                 frame_header_info() syntax (§5.18.2) could be read (parse stopped: {}); \
                 the §6.2.1 OBU payload must contain every mandatory frame-header syntax \
                 element",
                core.status.label()
            ),
        );
    }

    if let Some(violation) = core.sef_trailing_bits
        && let Some(message) = violation.violation_message()
    {
        report.err(
            "frame-header/sef-trailing-bits-invalid",
            "6.2.3",
            obu.offset,
            format!(
                "the show-existing-frame OBU payload's §5.2.3 trailing_bits() is malformed: \
                 {message}"
            ),
        );
    }

    if let Some(idx) = core.bridge_frame_ref_idx
        && let Some(inter) = active_sequence.inter.as_ref()
        && idx >= u32::from(inter.num_ref_frames)
    {
        report.err(
            "frame-header/bridge-ref-index-out-of-range",
            "6.17.2",
            obu.offset,
            format!(
                "bridge_frame_ref_idx {idx} must be less than NumRefFrames {}",
                inter.num_ref_frames
            ),
        );
    }

    if let Some(inter) = core.inter.as_ref() {
        if let Some(num_total_refs) = inter.num_total_refs {
            if let Some(seq_inter) = active_sequence.inter.as_ref() {
                const REFS_PER_FRAME: u32 = 7;
                let active_num_ref_frames = REFS_PER_FRAME.min(u32::from(seq_inter.num_ref_frames));
                if num_total_refs > active_num_ref_frames {
                    report.err(
                        "frame-header/num-total-refs-out-of-range",
                        "6.17.2",
                        obu.offset,
                        format!(
                            "num_total_refs {num_total_refs} must be <= ActiveNumRefFrames \
                             {active_num_ref_frames} = Min({REFS_PER_FRAME}, NumRefFrames {})",
                            seq_inter.num_ref_frames
                        ),
                    );
                }
            }
            if inter.signal_primary_ref_frame == Some(true)
                && let Some(primary_ref_frame) = inter.primary_ref_frame
                && primary_ref_frame != PRIMARY_REF_NONE
                && u32::from(primary_ref_frame) >= num_total_refs
            {
                report.err(
                    "frame-header/primary-ref-frame-out-of-range",
                    "6.17.2",
                    obu.offset,
                    format!(
                        "primary_ref_frame {primary_ref_frame} is neither PRIMARY_REF_NONE \
                         ({PRIMARY_REF_NONE}) nor < NumTotalRefs ({num_total_refs})"
                    ),
                );
            }
        }
        if inter.use_bru == Some(true) {
            if let (Some(bru_ref), Some(num_total_refs)) = (inter.bru_ref, inter.num_total_refs)
                && bru_ref >= num_total_refs
            {
                report.err(
                    "frame-header/bru-ref-out-of-range",
                    "6.17.2",
                    obu.offset,
                    format!(
                        "bru_ref {bru_ref} must be < NumTotalRefs ({num_total_refs}) when use_bru == 1"
                    ),
                );
            }
            if core.immediate_output_frame == Some(false) {
                report.err(
                    "frame-header/bru-without-immediate-output",
                    "6.17.2",
                    obu.offset,
                    "use_bru == 1 requires immediate_output_frame == 1",
                );
            }
        }
        if inter.has_invalid_ref_frame_idx {
            report.err(
                "frame-header/ref-frame-idx-invalid-slot",
                "6.17.2",
                obu.offset,
                "a ref_frame_idx[i] names an invalid or out-of-range reference slot",
            );
        }
    }

    let derived_is_mfh_default = core.frame_size_override_flag == Some(false)
        && !core.cur_mfh_id.is_zero()
        && mfh_stored_dims.is_some();
    if !derived_is_mfh_default
        && let Some(size) = core.frame_size
        && (size.width > max_width || size.height > max_height)
    {
        report.err(
            "frame-header/frame-size-exceeds-sequence-max",
            "6.17.4.1",
            obu.offset,
            format!(
                "frame_header_info() derives FrameWidth={}, FrameHeight={}, which \
                 exceeds the active sequence maximum {}x{}",
                size.width, size.height, max_width, max_height
            ),
        );
    }

    if core.forbidden_ref_long_term_id {
        report.err(
            "frame-header/ref-long-term-id-reserved",
            "6.17.2",
            obu.offset,
            "a ref_long_term_id[i] equals the reserved (1 << long_term_frame_id_bits) - 1"
                .to_owned(),
        );
    }

    if core.immediate_output_frame == Some(false) && core.refresh_frame_flags == Some(0) {
        report.err(
            "frame-header/refresh-frame-flags-zero-on-deferred-output",
            "6.17.2",
            obu.offset,
            "immediate_output_frame == 0 requires refresh_frame_flags to be nonzero".to_owned(),
        );
    }

    if active_sequence.general.still_picture
        && (matches!(core.frame_type, Some(frame_type) if frame_type != FrameType::Key)
            || core.immediate_output_frame == Some(false))
    {
        report.err(
            "frame-header/still-picture-requires-key-frame",
            "6.17.2",
            obu.offset,
            "a still_picture sequence requires a KEY_FRAME with immediate_output_frame == 1"
                .to_owned(),
        );
    }

    if let Some(tile_info) = core.tile_info.as_ref() {
        frame_tile_info_checks(tile_info, obu, report);
        if obu.header.obu_type.is_tile_group()
            && core.status == FrameHeaderParseStatus::IntraHeaderComplete
            && core.frame_is_intra == Some(true)
        {
            tile_group_structure_checks(
                obu,
                reader,
                TileGroupLayout::from(tile_info),
                tile_info.tile_size_bytes,
                true,
                report,
            );
        }
    }

    let qm_levels_mask = if let Some(setup_qm) = core.setup_qm_params.as_ref() {
        frame_qm_reference_checks(setup_qm, active_sequence, qm_state, options, obu, report)
    } else {
        0
    };

    if let Some(ccso) = core.ccso_params.as_ref() {
        frame_ccso_params_checks(ccso, obu, report);
    }

    let film_grain_rap_slot = if let Some(film_grain) = core
        .sef_film_grain
        .as_ref()
        .or_else(|| core.intra_tail.as_ref().map(|tail| &tail.film_grain))
    {
        frame_film_grain_reference_checks(
            *film_grain,
            film_grain_state,
            active_sequence,
            options,
            obu,
            report,
        )
    } else {
        None
    };

    let rap_refs = FrameRapReferences {
        film_grain_slot: film_grain_rap_slot,
        qm_levels_mask,
    };

    let Some(num_ref_frames) = active_sequence
        .inter
        .as_ref()
        .map(|inter| u32::from(inter.num_ref_frames))
    else {
        return rap_refs;
    };
    let Some(refresh) = core.refresh_frame_flags else {
        return rap_refs;
    };
    let Some(all_slots_plus_1) = 1u32.checked_shl(num_ref_frames) else {
        return rap_refs;
    };

    if refresh >= all_slots_plus_1 {
        report.err(
            "frame-header/frame-to-refresh-out-of-range",
            "6.17.2",
            obu.offset,
            format!(
                "refresh_frame_flags {refresh:#x} sets a reference slot at or beyond \
                 NumRefFrames {num_ref_frames} (frame_to_refresh must be less than NumRefFrames)"
            ),
        );
    }

    if core.frame_type == Some(FrameType::IntraOnly)
        && num_ref_frames > 1
        && refresh == all_slots_plus_1 - 1
    {
        report.err(
            "frame-header/intra-only-refresh-all-slots",
            "6.17.2",
            obu.offset,
            format!(
                "an INTRA_ONLY_FRAME with NumRefFrames {num_ref_frames} must not set \
                 refresh_frame_flags to all slots"
            ),
        );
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
                        "frame_header_copy() differs from the first tile group's frame header: \
                         header_bit[{mismatch_bit}] is not equal to the bit at offset \
                         {mismatch_bit} of the first frame header (NumFrameHeaderBits == {}); \
                         the differing bit is at byte {mismatch_byte}, bit {mismatch_bit_in_byte} \
                         (MSB-first) of the OBU payload",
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
                    "the OBU payload ends inside frame_header_copy() after {available_bits} of \
                     {} header_bit f(1) reads; frame_header( isFirst == 0 ) must contain exactly \
                     NumFrameHeaderBits copied bits (§ 5.18.1), read from the § 6.2.1 OBU payload",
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

fn core_output_class(core: Option<&FrameHeaderCore>) -> Option<bool> {
    let core = core?;
    match (core.immediate_output_frame, core.implicit_output_frame) {
        (Some(immediate), Some(implicit)) => Some(immediate || implicit),
        (Some(true), _) | (_, Some(true)) => Some(true),
        _ => None,
    }
}

impl ValidatorContext {
    pub(super) fn prelim_seg_role_for_frame(
        obu_type: ObuType,
        is_first_tile_group: Option<bool>,
    ) -> SegRole {
        match obu_type {
            ObuType::LeadingSef | ObuType::RegularSef => SegRole::SefFrame,
            ObuType::BridgeFrame => SegRole::BridgeFrame { output: None },
            ObuType::LeadingTip | ObuType::RegularTip => SegRole::TipFrame { output: None },
            _ if obu_type.is_tile_group() => SegRole::TileFrame {
                is_first_tile_group,
                output: None,
            },
            _ => SegRole::Padding,
        }
    }

    pub(super) fn seg_role_for(&self, obu: &ObuEnvelope<'_>, frame: &ObservedFrame) -> SegRole {
        let obu_type = obu.header.obu_type;
        if obu_type == ObuType::Padding {
            return SegRole::Padding;
        }
        match obu_type {
            ObuType::ContentInterpretation => SegRole::ContentInterpretation,
            ObuType::MultiFrameHeader => SegRole::MultiFrameHeader,
            ObuType::BufferRemovalTiming => SegRole::BufferRemovalTiming,
            ObuType::QuantizationMatrix => SegRole::QuantizationMatrix,
            ObuType::FilmGrain => SegRole::FilmGrain,
            ObuType::MetadataShort | ObuType::MetadataGroup => SegRole::Metadata {
                is_suffix: metadata_is_suffix(obu),
            },
            ObuType::LeadingSef | ObuType::RegularSef => SegRole::SefFrame,
            ObuType::BridgeFrame => SegRole::BridgeFrame {
                output: self.bridge_output_class(obu),
            },
            ObuType::LeadingTip | ObuType::RegularTip => SegRole::TipFrame {
                output: core_output_class(frame.core.as_ref()),
            },
            _ if obu_type.is_tile_group() => SegRole::TileFrame {
                is_first_tile_group: frame.is_first_tile_group,
                output: core_output_class(frame.core.as_ref()),
            },
            _ => SegRole::Padding,
        }
    }

    fn bridge_output_class(&self, obu: &ObuEnvelope<'_>) -> Option<bool> {
        let seq_id =
            self.active_sequence_by_xlayer[usize::from(obu.header.extended_layer_id.get())]?;
        let seq = self
            .hls
            .sequence_header(obu.header.extended_layer_id, seq_id)?;
        Some(seq.general.single_picture_header_flag)
    }

    pub(super) fn frame_is_first_tile_group(obu: &ObuEnvelope<'_>) -> Option<bool> {
        if !obu.header.obu_type.is_tile_group() {
            return None;
        }
        obu.payload.first().map(|&byte| (byte & 0x80) != 0)
    }

    #[expect(clippy::match_same_arms)]
    pub(super) fn celu_role_for(obu: &ObuEnvelope<'_>) -> CeluRole {
        match obu.header.obu_type {
            ObuType::Padding => CeluRole::Padding,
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
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
        boundary: Option<FrameBoundary>,
    ) -> (FrameFacts, Option<u32>) {
        let obu_type = obu.header.obu_type;
        let leadingness = frame_leadingness(obu_type);

        let type_decided = if obu_type == ObuType::BridgeFrame {
            self.bridge_output_class(obu)
        } else {
            type_decided_output(obu_type)
        };

        let (flag_output, order_hint, bits) = match core {
            Some(core) => {
                let flag_output = core_output_class(Some(core));
                let bits = self.active_sequence_by_xlayer
                    [usize::from(obu.header.extended_layer_id.get())]
                .and_then(|seq_id| {
                    self.hls
                        .sequence_header(obu.header.extended_layer_id, seq_id)
                })
                .and_then(|seq| seq.inter.as_ref())
                .map(|inter| u32::from(inter.order_hint_bits));
                (flag_output, core.order_hint_lsb, bits)
            }
            None => (None, None, None),
        };

        let output = type_decided.or(flag_output);

        (
            FrameFacts {
                obu_type,
                boundary: boundary.unwrap_or(FrameBoundary::OpensNewUnit),
                output,
                order_hint,
                order_hint_bits: bits,
                leadingness,
            },
            bits,
        )
    }
}

pub(super) fn tile_group_structure_checks(
    obu: &ObuEnvelope<'_>,
    reader: &mut BitReader<'_>,
    layout: TileGroupLayout,
    tile_size_bytes_field: Option<u32>,
    is_first: bool,
    report: &mut ValidationReport,
) {
    let num_tiles = layout.num_tiles;
    let Ok(structure) = parse_tile_group_structure(reader, layout, obu.payload.len() as u64) else {
        report.err(
            "tile-group/byte-alignment-zero-bit",
            "6.2.4",
            obu.offset,
            "the §5.19 tile_group_obu() byte_alignment() padding contains a non-zero \
             zero_bit (§6.2.4 requires every alignment bit to be 0)"
                .to_owned(),
        );
        return;
    };

    if structure.outcome == TileGroupStructureOutcome::Truncated {
        report.err(
            "tile-group/truncated-structure",
            "6.2.1",
            obu.offset,
            "the OBU payload ends inside the §5.19 tile_group_obu() structure \
             (tile_start_and_end_present_flag / tg_start / tg_end / byte_alignment) before \
             it could be read; the §6.2.1 OBU payload must contain every mandatory \
             tile-group syntax element"
                .to_owned(),
        );
        return;
    }

    if is_first && structure.tile_start_and_end_present_flag && structure.tg_start != 0 {
        report.err(
            "tile-group/first-tg-start-not-zero",
            "6.18",
            obu.offset,
            format!(
                "the first tile group codes tg_start={}, but §6.18 requires tg_start to \
                 equal TileNum at tile_group_payload, which is 0 for the first tile group \
                 of the coded frame (§5.19 mirror :3956)",
                structure.tg_start
            ),
        );
    }

    if structure.tg_end < structure.tg_start {
        report.err(
            "tile-group/tg-end-before-tg-start",
            "6.18",
            obu.offset,
            format!(
                "the tile group codes tg_end={} < tg_start={}, but §6.18 requires tg_end to \
                 be greater than or equal to tg_start",
                structure.tg_end, structure.tg_start
            ),
        );
    }

    if structure.tile_start_and_end_present_flag
        && num_tiles > 0
        && structure.tg_end > num_tiles - 1
    {
        report.err(
            "tile-group/tg-end-out-of-range",
            "6.18",
            obu.offset,
            format!(
                "the tile group codes tg_end={}, which exceeds NumTiles-1={} (§6.18: tg_end \
                 is a zero-based tile index and the last tile group's tg_end is NumTiles-1)",
                structure.tg_end,
                num_tiles - 1
            ),
        );
    }

    if structure.tg_end < structure.tg_start || (num_tiles > 0 && structure.tg_end > num_tiles - 1)
    {
        return;
    }
    tile_group_framing_checks(obu, &structure, tile_size_bytes_field, report);
}

pub(super) fn tile_group_framing_checks(
    obu: &ObuEnvelope<'_>,
    structure: &splot_core::headers::tile_group::TileGroupStructure,
    tile_size_bytes_field: Option<u32>,
    report: &mut ValidationReport,
) {
    let (Some(header_bytes), Some(payload_size)) = (structure.header_bytes, structure.payload_size)
    else {
        return;
    };

    let num_tiles_in_group = u64::from(structure.tg_end - structure.tg_start) + 1;
    let tile_size_bytes = match tile_size_bytes_field {
        Some(tsb) if (1..=4).contains(&tsb) => tsb,
        None if num_tiles_in_group == 1 => 1,
        _ => return,
    };

    let start = usize::try_from(header_bytes).unwrap_or(usize::MAX);
    let end = usize::try_from(header_bytes.saturating_add(payload_size)).unwrap_or(usize::MAX);
    let Some(region) = obu.payload.get(start..end.min(obu.payload.len())) else {
        return;
    };

    let Some(defect) = check_tile_group_framing(
        region,
        structure.tg_start,
        structure.tg_end,
        tile_size_bytes,
        false,
    ) else {
        return;
    };

    let region_base = obu.payload_offset().get().saturating_add(header_bytes);
    let anchor = ByteOffset::new(region_base.saturating_add(defect.size_field_offset()));

    match defect {
        TileFramingDefect::SizeFieldTruncated {
            tile_num,
            available,
            ..
        } => {
            report.err(
                "tile-payload/size-field-truncated",
                "5.20.1",
                anchor,
                format!(
                    "the §5.20.1 tile_group_payload() size field for TileNum={tile_num} is \
                         truncated: tile_size_minus_1 le(TileSizeBytes={tile_size_bytes}) needs \
                         {tile_size_bytes} bytes but only {available} remain in the payload \
                         region (§4.11.5 reads exactly TileSizeBytes bytes; §6.2.1 the OBU \
                         payload must contain every mandatory tile syntax element)"
                ),
            );
        }
        TileFramingDefect::TileSizeOverflowsPayload {
            tile_num,
            tile_size,
            tile_size_bytes: tsb,
            remaining,
            ..
        } => {
            report.err(
                "tile-payload/tile-size-overflows-payload",
                "5.20.1",
                anchor,
                format!(
                    "the §5.20.1 tile_group_payload() framing for TileNum={tile_num} \
                         overflows the payload region: tileSize={tile_size} + \
                         TileSizeBytes={tsb} exceeds the {remaining} bytes still available, so \
                         the bookkeeping sz -= tileSize + TileSizeBytes (mirror :8571) would go \
                         negative"
                ),
            );
        }
        TileFramingDefect::ZeroSizeTile { tile_num, .. } => {
            report.err(
                "tile-payload/zero-size-tile",
                "8.2.4",
                anchor,
                format!(
                    "the §5.20.1 tile_group_payload() framing gives TileNum={tile_num} a \
                         zero-size coded tile: init_symbol(0) starts SymbolMaxBits at -15 \
                         (§8.2.2, mirror 08:87) and the counter only decreases, so the \
                         §8.2.4 exit_symbol() requirement SymbolMaxBits >= -14 (mirror 08:342) \
                         can never be satisfied"
                ),
            );
        }
        _ => {}
    }
}

pub(super) fn frame_tile_info_checks(
    tile_info: &TileInfo,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    if tile_info.tile_cols > MAX_TILE_COLS {
        report.err(
            "frame-header/tile-cols-out-of-range",
            "6.17.7.2",
            obu.offset,
            format!(
                "tile_info() derives TileCols {}, which must be less than or equal to \
                 MAX_TILE_COLS ({MAX_TILE_COLS})",
                tile_info.tile_cols
            ),
        );
    }
    if tile_info.tile_rows > MAX_TILE_ROWS {
        report.err(
            "frame-header/tile-rows-out-of-range",
            "6.17.7.2",
            obu.offset,
            format!(
                "tile_info() derives TileRows {}, which must be less than or equal to \
                 MAX_TILE_ROWS ({MAX_TILE_ROWS})",
                tile_info.tile_rows
            ),
        );
    }
    let tile_count = u64::from(tile_info.tile_cols) * u64::from(tile_info.tile_rows);
    if u64::from(tile_info.context_update_tile_id) >= tile_count {
        report.err(
            "frame-header/context-update-tile-id-out-of-range",
            "6.17.7.2",
            obu.offset,
            format!(
                "context_update_tile_id {} must be less than TileCols * TileRows ({} * {})",
                tile_info.context_update_tile_id, tile_info.tile_cols, tile_info.tile_rows
            ),
        );
    }
}

pub(super) fn frame_ccso_params_checks(
    ccso: &CcsoParams,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    for (plane, params) in ccso.planes.iter().enumerate() {
        if params.ccso_ext_filter == Some(7) {
            report.err(
                "frame-header/ccso-ext-filter-reserved",
                "6.17.7.8",
                obu.offset,
                format!(
                    "ccso_ext_filter for plane {plane} is 7, which is the reserved value \
                     §6.17.7.8 forbids"
                ),
            );
        }
        if let Some(max_band_log2) = params.ccso_max_band_log2 {
            let max_band = 1u32 << u32::from(max_band_log2);
            if max_band > CCSO_BAND_NUM {
                report.err(
                    "frame-header/ccso-max-band-out-of-range",
                    "6.17.7.8",
                    obu.offset,
                    format!(
                        "ccso_max_band_log2 for plane {plane} is {max_band_log2}, so \
                         1 << ccso_max_band_log2 == {max_band} exceeds CCSO_BAND_NUM \
                         ({CCSO_BAND_NUM})"
                    ),
                );
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct ReferenceStateTracker {
    layers: [Option<Box<ReferenceHeaderState>>; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameRefUpdate {
    ClkReset {
        num_ref_frames: usize,
        refresh_frame_flags: u32,
        facts: RefSlotFacts,
        saved_gm: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams),
    },
    Refresh {
        refresh_frame_flags: u32,
        is_key_or_switch: bool,
        facts: RefSlotFacts,
        saved_gm: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams),
    },
    SefNoUpdate,
    PoisonAll,
}

impl ReferenceStateTracker {
    pub(super) fn apply(&mut self, xlayer: ExtendedLayerId, update: &FrameRefUpdate) {
        let layer = self.layers[usize::from(xlayer.get())].get_or_insert_default();
        match *update {
            FrameRefUpdate::ClkReset {
                num_ref_frames,
                refresh_frame_flags,
                facts,
                saved_gm,
            } => {
                layer.clk_reset(num_ref_frames);
                layer.apply_refresh(refresh_frame_flags, true, facts);
                layer.set_saved_gm(refresh_frame_flags, true, saved_gm.0, saved_gm.1);
            }
            FrameRefUpdate::Refresh {
                refresh_frame_flags,
                is_key_or_switch,
                facts,
                saved_gm,
            } => {
                layer.apply_refresh(refresh_frame_flags, is_key_or_switch, facts);
                layer.set_saved_gm(
                    refresh_frame_flags,
                    is_key_or_switch,
                    saved_gm.0,
                    saved_gm.1,
                );
            }
            FrameRefUpdate::SefNoUpdate => {}
            FrameRefUpdate::PoisonAll => layer.poison_all(),
        }
    }

    pub(super) fn prepare_for_frame(
        &mut self,
        xlayer: ExtendedLayerId,
        obu_type: ObuType,
        first_picture_in_tu: bool,
    ) {
        if let Some(layer) = self.layers[usize::from(xlayer.get())].as_deref_mut() {
            layer.prepare_for_frame(obu_type, first_picture_in_tu);
        }
    }

    pub(super) fn note_frame(
        &mut self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
        obu_type: ObuType,
        first_picture_in_tu: bool,
        refresh_frame_flags: u32,
    ) {
        if let Some(layer) = self.layers[usize::from(xlayer.get())].as_deref_mut() {
            layer.note_open_loop_frame(mlayer, obu_type, first_picture_in_tu, refresh_frame_flags);
        }
    }

    pub(super) fn slot(&self, xlayer: ExtendedLayerId, idx: usize) -> RefSlotState {
        self.layers[usize::from(xlayer.get())]
            .as_deref()
            .map_or(RefSlotState::Unknown, |layer| layer.slot(idx))
    }

    pub(super) fn layer_slots(&self, xlayer: ExtendedLayerId) -> &[RefSlotState] {
        self.layers[usize::from(xlayer.get())]
            .as_deref()
            .map_or(&[], |layer| layer.slots.as_slice())
    }

    #[expect(clippy::option_option)]
    pub(super) fn slot_long_term_id(
        &self,
        xlayer: ExtendedLayerId,
        idx: usize,
    ) -> Option<Option<u32>> {
        self.layers[usize::from(xlayer.get())]
            .as_deref()
            .and_then(|layer| layer.slot_long_term_id(idx))
    }

    pub(super) fn known_for(&self, xlayer: ExtendedLayerId) -> Option<&ReferenceHeaderState> {
        self.layers[usize::from(xlayer.get())]
            .as_deref()
            .filter(|layer| !layer.has_unknown_active_slots())
    }
}

fn slot_facts(
    order_hints: (Option<u32>, Option<u32>),
    dimensions: (Option<u32>, Option<u32>),
    base_q_idx: Option<u32>,
    quantizer_deltas: (Option<i32>, Option<i32>),
    output_flags: (Option<bool>, Option<bool>),
    frame_type: Option<FrameType>,
    long_term_id: Option<i32>,
) -> Option<RefSlotFacts> {
    Some(RefSlotFacts {
        order_hint: order_hints.0?,
        order_hint_lsb: order_hints.1?,
        width: dimensions.0?,
        height: dimensions.1?,
        base_q_idx: base_q_idx?,
        delta_q_u_ac: quantizer_deltas.0?,
        delta_q_v_ac: quantizer_deltas.1?,
        implicit_output_frame: output_flags.0?,
        immediate_output_frame: output_flags.1?,
        frame_type: frame_type?,
        long_term_id: long_term_id.and_then(|id| u32::try_from(id).ok()),
        lr_frame_filter_class_counts: [0; 3],
        mlayer_id: 0,
        tlayer_id: 0,
        num_total_refs: IDENTITY_GLOBAL_MOTION.0,
    })
}

impl ValidatorContext {
    pub(super) fn observe_reference_state(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_picture_in_tu: bool,
        core: Option<&FrameHeaderCore>,
        boundary: Option<FrameBoundary>,
        report: &mut ValidationReport,
    ) {
        let Some(boundary) = boundary else {
            return;
        };
        match boundary {
            FrameBoundary::ContinuesUnit => {}
            FrameBoundary::OpensNewUnit => {
                self.commit_pending_ref_update();
                self.reference_state.prepare_for_frame(
                    obu.header.extended_layer_id,
                    obu.header.obu_type,
                    first_picture_in_tu,
                );
                self.reference_state_checks(obu, core, report);
                let update = self.derive_ref_update(obu, core);
                self.pending_ref_update = Some((obu.header, first_picture_in_tu, update));
            }
            FrameBoundary::Ambiguous => {
                self.commit_pending_ref_update();
                self.pending_ref_update =
                    Some((obu.header, first_picture_in_tu, FrameRefUpdate::PoisonAll));
            }
        }
    }

    pub(super) fn commit_pending_ref_update(&mut self) {
        if let Some((header, first_picture_in_tu, update)) = self.pending_ref_update.take() {
            self.reference_state
                .apply(header.extended_layer_id, &update);
            if let FrameRefUpdate::Refresh {
                refresh_frame_flags,
                ..
            } = update
            {
                self.reference_state.note_frame(
                    header.extended_layer_id,
                    header.embedded_layer_id,
                    header.obu_type,
                    first_picture_in_tu,
                    refresh_frame_flags,
                );
            }
        }
    }

    pub(super) fn derive_ref_update(
        &self,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
    ) -> FrameRefUpdate {
        let Some(core) = core else {
            return FrameRefUpdate::PoisonAll;
        };

        if !matches!(
            core.status,
            FrameHeaderParseStatus::IntraHeaderComplete
                | FrameHeaderParseStatus::InterHeaderComplete
                | FrameHeaderParseStatus::ShowExistingFrameComplete
        ) {
            return FrameRefUpdate::PoisonAll;
        }

        if core.show_existing_frame == Some(true) {
            return FrameRefUpdate::SefNoUpdate;
        }

        let (Some(refresh_frame_flags), Some(frame_type)) =
            (core.refresh_frame_flags, core.frame_type)
        else {
            return FrameRefUpdate::PoisonAll;
        };
        let quantizer = core
            .quantization_params
            .map(|quant| (quant.base_q_idx, quant.delta_q_u_ac, quant.delta_q_v_ac))
            .or_else(|| {
                infer_tip_output_quantizer(
                    core,
                    obu.header.extended_layer_id,
                    &self.reference_state,
                )
            });
        let Some(mut facts) = slot_facts(
            (core.order_hint, core.order_hint_lsb),
            (
                core.frame_size.map(|size| size.width),
                core.frame_size.map(|size| size.height),
            ),
            quantizer.map(|values| values.0),
            (
                quantizer.map(|values| values.1),
                quantizer.map(|values| values.2),
            ),
            (core.implicit_output_frame, core.immediate_output_frame),
            core.frame_type,
            core.long_term_id,
        ) else {
            return FrameRefUpdate::PoisonAll;
        };
        let (num_total_refs, saved_order_hints, saved_gm_params) = core.saved_global_motion_state();
        facts.num_total_refs = num_total_refs;
        let saved_gm = (saved_order_hints, saved_gm_params);
        facts.mlayer_id = obu.header.embedded_layer_id.get();
        facts.tlayer_id = obu.header.temporal_layer_id.get();

        if let Some(lr) = core.lr_params.as_ref() {
            for (plane, params) in lr.planes.iter().enumerate() {
                if params.frame_filters_on {
                    facts.lr_frame_filter_class_counts[plane] =
                        params.num_filter_classes.unwrap_or(1);
                }
            }
        }

        if core.starts_cvs && obu.header.obu_type == ObuType::ClosedLoopKey {
            let num_ref_frames = self.active_sequence_by_xlayer
                [usize::from(obu.header.extended_layer_id.get())]
            .and_then(|seq_id| {
                self.hls
                    .sequence_header(obu.header.extended_layer_id, seq_id)
            })
            .and_then(|seq| seq.inter.as_ref())
            .map_or(MAX_REF_FRAMES, |inter| usize::from(inter.num_ref_frames));
            return FrameRefUpdate::ClkReset {
                num_ref_frames,
                refresh_frame_flags,
                facts,
                saved_gm,
            };
        }

        FrameRefUpdate::Refresh {
            refresh_frame_flags,
            is_key_or_switch: is_key_or_switch(frame_type),
            facts,
            saved_gm,
        }
    }

    pub(super) fn reference_state_checks(
        &self,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
        report: &mut ValidationReport,
    ) {
        let Some(core) = core else {
            return;
        };
        if core.show_existing_frame == Some(true)
            && let Some(idx) = core.frame_to_show_map_idx
            && self
                .reference_state
                .slot(obu.header.extended_layer_id, idx as usize)
                == RefSlotState::Invalid
        {
            report.err(
                "frame-header/show-existing-frame-invalid-slot",
                "6.17.2",
                obu.offset,
                format!(
                    "show-existing-frame references reference slot frame_to_show_map_idx {idx}, \
                     but the §7.23 reference-frame buffer state proves RefValid[{idx}] == 0 \
                     (the slot was invalidated by a CLK reset and not refreshed since)"
                ),
            );
        }

        let Some(inter) = core.inter.as_ref() else {
            return;
        };
        let xlayer = obu.header.extended_layer_id;
        if let Some(&idx) = inter
            .ref_frame_idx
            .iter()
            .find(|&&idx| self.reference_state.slot(xlayer, idx as usize) == RefSlotState::Invalid)
        {
            report.err(
                "frame-header/ref-frame-idx-invalid-slot",
                "6.17.2",
                obu.offset,
                format!("inter frame ref_frame_idx names invalid reference slot {idx}"),
            );
        }

        if let Some(size) = core.frame_size {
            for &idx in &inter.ref_frame_idx {
                let RefSlotState::Valid(facts) = self.reference_state.slot(xlayer, idx as usize)
                else {
                    continue;
                };
                if size.width.saturating_mul(2) < facts.width
                    || size.height.saturating_mul(2) < facts.height
                    || size.width > facts.width.saturating_mul(16)
                    || size.height > facts.height.saturating_mul(16)
                {
                    report.err(
                        "frame-header/ref-frame-scale-ratio",
                        "6.17.2",
                        obu.offset,
                        format!(
                            "inter frame {}x{} reference slot {idx} ({}x{}) violates 1/16..=2x scaling ratio",
                            size.width, size.height, facts.width, facts.height
                        ),
                    );
                    break;
                }
            }
        }

        if inter.use_bru == Some(true)
            && let Some(bru_ref) = inter.bru_ref
            && let Some(&idx) = inter.ref_frame_idx.get(bru_ref as usize)
        {
            if let Some(size) = core.frame_size
                && let RefSlotState::Valid(facts) = self.reference_state.slot(xlayer, idx as usize)
                && (facts.width != size.width || facts.height != size.height)
            {
                report.err(
                    "frame-header/bru-ref-frame-size-mismatch",
                    "6.17.2",
                    obu.offset,
                    format!(
                        "BRU frame {}x{} does not match bru_ref={bru_ref} slot {idx} dimensions {}x{}",
                        size.width, size.height, facts.width, facts.height
                    ),
                );
            }
            if let Some(refresh_frame_flags) = inter.refresh_frame_flags
                && idx < u32::BITS
                && (refresh_frame_flags & (1u32 << idx)) == 0
            {
                report.err(
                    "frame-header/bru-ref-refresh-flag-unset",
                    "6.17.2",
                    obu.offset,
                    format!(
                        "BRU frame refresh_frame_flags {refresh_frame_flags:#x} does not set bru_ref={bru_ref} slot {idx}"
                    ),
                );
            }
        }

        if obu.header.obu_type == ObuType::RasFrame {
            for &idx in &inter.ref_frame_idx {
                let Some(slot_lt) = self.reference_state.slot_long_term_id(xlayer, idx as usize)
                else {
                    continue;
                };
                if !slot_lt.is_some_and(|id| core.ref_long_term_ids.contains(&id)) {
                    report.err(
                        "frame-header/ras-ref-long-term-id-not-in-use",
                        "6.17.2",
                        obu.offset,
                        format!(
                            "OBU_RAS_FRAME slot {idx} RefLongTermId {slot_lt:?} is not in ref_long_term_ids {:?}",
                            core.ref_long_term_ids
                        ),
                    );
                    break;
                }
            }
        }

        if inter
            .tip_frame_mode
            .is_some_and(|mode| mode != TipFrameMode::Disabled)
            && let Some([(past_slot, past), (future_slot, future)]) =
                tip_reference_pair(core, inter, xlayer, &self.reference_state)
            && !past.is_motion_field_eligible_by_frame_type()
            && !future.is_motion_field_eligible_by_frame_type()
        {
            report.err(
                "frame-header/tip-ref-pair-ineligible-frame-type",
                "7.9",
                obu.offset,
                format!(
                    "TIP frame ClosestPast (slot {past_slot}, {}) / ClosestFuture (slot {future_slot}, {}) pair has no inter-eligible reference",
                    past.frame_type.label(),
                    future.frame_type.label(),
                ),
            );
        }
    }
}

fn tip_reference_pair<'a>(
    core: &FrameHeaderCore,
    inter: &InterControl,
    xlayer: ExtendedLayerId,
    reference_state: &'a ReferenceStateTracker,
) -> Option<[(u32, &'a RefSlotFacts); 2]> {
    use splot_core::headers::frame::{REFS_PER_FRAME, ReferenceOrder, ReferenceOrderEntry};
    use splot_core::tile::InlineVec;

    let current = i32::try_from(core.order_hint?).ok()?;
    let slots = reference_state.layer_slots(xlayer);
    let facts = |index: usize| slots.get(index).and_then(RefSlotState::facts);
    let mut refs = InlineVec::<ReferenceOrderEntry, REFS_PER_FRAME>::default();
    for &slot in &inter.ref_frame_idx {
        let index = slot as usize;
        let hint = facts(index)?.order_hint;
        if hint != RESTRICTED_ORDER_HINT {
            refs.push(ReferenceOrderEntry::new(index, hint)?)?;
        }
    }
    let [past, future] = ReferenceOrder::new(&mut refs, current).tip_pair()?;
    Some([
        (past.index as u32, facts(past.index)?),
        (future.index as u32, facts(future.index)?),
    ])
}

fn infer_tip_output_quantizer(
    core: &FrameHeaderCore,
    xlayer: ExtendedLayerId,
    reference_state: &ReferenceStateTracker,
) -> Option<(u32, i32, i32)> {
    let inter = core.inter.as_ref()?;
    if inter.tip_frame_mode != Some(TipFrameMode::AsOutput) {
        return None;
    }

    let [(_, past), (_, future)] = tip_reference_pair(core, inter, xlayer, reference_state)?;
    Some((
        u32::try_from((u64::from(past.base_q_idx) + u64::from(future.base_q_idx) + 1) >> 1).ok()?,
        ((i64::from(past.delta_q_u_ac) + i64::from(future.delta_q_u_ac) + 1) >> 1)
            .try_into()
            .ok()?,
        ((i64::from(past.delta_q_v_ac) + i64::from(future.delta_q_v_ac) + 1) >> 1)
            .try_into()
            .ok()?,
    ))
}
