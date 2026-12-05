// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header observation and activation checks.

use super::*;

/// Single-pass parsed facts for a frame-bearing OBU, shared across segmentation,
/// frame-header copy checks, CELU tracking, and reference-state updates.
#[derive(Default)]
pub(super) struct ObservedFrame {
    pub(super) is_first_tile_group: Option<bool>,
    pub(super) core: Option<FrameHeaderCore>,
}

/// Builds a frame-header reference diagnostic located at `obu`.
pub(super) fn frame_header_error(
    rule_id: &'static str,
    spec_section: &'static str,
    obu: &ObuEnvelope<'_>,
    message: String,
) -> Diagnostic {
    Diagnostic::error(rule_id, message)
        .with_spec_section(spec_section)
        .with_byte_offset(obu.offset)
}

/// Builds the `hls/unavailable-multi-frame-header` diagnostic (AV2 § 7.3.8.7).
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
    /// Resets the §6.12/§6.13 coded-frame windows for quantizer-matrix and film-grain
    /// state at any coded frame, including a SEF (the § 7.3.3 grammar makes a SEF its
    /// own coded frame unit and calls it a frame, so it is a coded-frame boundary for
    /// both the QM between-coded-frames window and the film-grain coded-frame-unit
    /// window — see [`is_frame_bearing`]).
    pub(super) fn reset_coded_frame_window(&mut self, xlayer: ExtendedLayerId) {
        if let Some(state) = self.hls.layers[usize::from(xlayer.get())].as_deref_mut() {
            state.qm.reset_coded_frame_window();
            state.film_grain.reset_coded_frame_window();
        }
    }

    /// Observes a frame-bearing OBU — a tile-group OBU (tile group, switch, RAS
    /// frame) or a SEF / TIP / bridge frame — by parsing its frame-header prefix
    /// (best-effort) and running the HLS reference and sequence-activation checks
    /// (AV2 § 5.18.2 / § 7.3.8).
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
        let prior_seq = self.active_sequence_by_xlayer.get(&xlayer).copied();
        let prior_frame_confirmed = self.frame_confirmed_xlayers.contains(&xlayer);
        let prior_activation_cvs = self.frame_confirmed_activation_cvs.get(&xlayer).copied();
        self.check_single_active_sequence_header(
            obu,
            seq_id,
            prior_seq,
            prior_frame_confirmed,
            prior_activation_cvs,
            options,
            report,
        );

        let previous = self.active_sequence_by_xlayer.insert(xlayer, seq_id);
        let newly_confirmed = self.frame_confirmed_xlayers.insert(xlayer);
        self.frame_confirmed_activation_cvs
            .insert(xlayer, self.cvs.cvs_epoch(xlayer));
        self.frame_confirmed_activation_tu
            .insert(xlayer, self.cvs.tu_index);
        if let Some(activated) = self.hls.sequence(xlayer, seq_id) {
            if activated.offset.is_none() {
                self.sequence_fingerprints
                    .entry((xlayer, seq_id))
                    .or_insert((activated.fingerprint, self.cvs.tu_index));
            }
            self.frame_confirmed_activated_limits.insert(
                xlayer,
                (
                    activated.header.general.max_tlayer_id,
                    activated.header.general.max_mlayer_id,
                ),
            );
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
            let mut reference_scratch = ReferenceStateScratch::default();
            let reference_buffer = self
                .reference_state
                .view_into(xlayer, &mut reference_scratch)
                .unwrap_or_else(FrameReferenceStateView::unknown);
            Some(parse_frame_core(
                &mut reader,
                obu.header,
                first_picture_in_tu,
                active_sequence,
                mfh_record,
                &reference_buffer,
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

    /// Emits `hls/multiple-active-sequence-headers` (AV2 § 7.3.6) when a frame-confirmed
    /// activation of `new_seq` for `obu`'s extended layer follows an earlier
    /// frame-confirmed activation of a *different* sequence header within the *same*
    /// coded video sequence.
    ///
    /// AV2 § 7.3.6 (mirror `07-decoding-process.md` lines 613-616): "Within each
    /// extended layer, only one sequence header shall remain active for the duration of
    /// a coded video sequence, i.e., until a CLK is encountered for that extended layer.
    /// Additional sequence header OBUs with a different seq_header_id can be present in
    /// the bitstream but are not activated and have no effect on the decoding process
    /// until referenced by a subsequent CLK frame header."
    ///
    /// The four gates (design decision 5):
    /// 1. the prior activation for this extended layer was *frame-confirmed*
    ///    (`prior_frame_confirmed`) — an OBU-order fallback guess never fires the check,
    ///    because a guess a later frame can contradict could not be retracted;
    /// 2. no § 7.3.6 coded-video-sequence start intervened — the prior frame-confirmed
    ///    activation shares this activation's coded video sequence epoch
    ///    ([`CvsTracker::cvs_epoch`]); a CLK advances the epoch, so a re-activation
    ///    across a CLK (a legal new coded video sequence) does not match;
    /// 3. the newly activated `seq_header_id` differs from the prior one; and
    /// 4. caller-provided external HLS does not declare any sequence header — only a
    ///    *declared* external sequence header can be the out-of-band active header that
    ///    makes the in-band activation history unreliable. An external channel that
    ///    declares no sequence header (`Provided(ExternalHlsSet::new())`, or one
    ///    declaring only operating point sets) cannot supply an active header, so it does
    ///    not suppress (precedent: [`ValidatorContext::validate_active_sequence_limits`]).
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
        report.push(
            Diagnostic::error(
                "hls/multiple-active-sequence-headers",
                format!(
                    "obu_xlayer_id {} activates sequence header {} while sequence header {} is \
                     still active for the same coded video sequence; only one sequence header \
                     may remain active until a CLK starts a new coded video sequence",
                    xlayer.get(),
                    new_seq.get(),
                    prior_seq.get()
                ),
            )
            .with_spec_section("7.3.6")
            .with_byte_offset(obu.offset),
        );
    }

    /// Resolves a parsed frame header's sequence-header reference, emitting range and
    /// availability diagnostics (AV2 § 5.18.2 / § 7.3.8.6 / § 7.3.8.7). Returns the
    /// resolved `seq_header_id` for activation when the parsed header is available.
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
                report.push(frame_header_error(
                    "frame-header/seq-header-id-out-of-range",
                    "6.17",
                    obu,
                    format!(
                        "seq_header_id_in_frame_header {raw} must be less than MAX_SEQ_NUM \
                         ({MAX_SEQ_NUM})"
                    ),
                ));
                return None;
            }
            self.resolve_referenced_sequence_header(raw, obu, options, report)
        } else {
            let cur = prefix.cur_mfh_id;
            if !cur.in_range() {
                report.push(frame_header_error(
                    "frame-header/cur-mfh-id-out-of-range",
                    "6.17",
                    obu,
                    format!(
                        "cur_mfh_id {} must be less than MAX_MFH_NUM ({MAX_MFH_NUM})",
                        cur.get()
                    ),
                ));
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
                    report.push(frame_header_error(
                        "frame-header/mfh-mlayer-dependency-missing",
                        "7.3.8.7",
                        obu,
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
                    ));
                }
                if !general.tlayer_dependency_map.depends_on(
                    frame_mlayer,
                    frame_tlayer,
                    mfh_tlayer_id,
                ) {
                    report.push(frame_header_error(
                        "frame-header/mfh-tlayer-dependency-missing",
                        "7.3.8.7",
                        obu,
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
                    ));
                }
            }
            resolved
        }
    }

    /// Resolves an in-range `seq_header_id` referenced by a frame header against the
    /// HLS store, emitting `hls/unavailable-sequence-header` (§ 7.3.8.6) — and the
    /// external-HLS advisory under the default — when unavailable. Returns the id only
    /// when the parsed header is available.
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
                report.push(
                    Diagnostic::error(
                        "hls/unavailable-sequence-header",
                        format!(
                            "frame header references sequence header {seq_header_id}, but no \
                             sequence header with that id is available{external_note}"
                        ),
                    )
                    .with_spec_section("7.3.8.6")
                    .with_byte_offset(obu.offset),
                );
                if matches!(options.external_hls, ExternalHlsMode::Disabled) {
                    report.push(external_hls_disabled_advisory(seq_header_id, obu));
                }
                None
            }
        }
    }
}
