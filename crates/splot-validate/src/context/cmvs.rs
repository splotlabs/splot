// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-multistream-video-sequence boundary and deferred CMVS checks.

use super::*;

pub(super) use splot_core::hls_state::cmvs::{CmvsState, MonotonicVerdict};

pub(super) type CmvsTracker = splot_core::hls_state::cmvs::CmvsTracker<Diagnostic>;

impl ValidatorContext {
    /// Uses the new CMVS window when this temporal unit opens one, otherwise the prior
    /// window if completion closed it. The preceding MSDO remains independent of the window.
    pub(super) fn doh_constraint_flag_active_for_completed_tu(
        &self,
        cmvs_window_before_completion: Option<u64>,
    ) -> bool {
        let governing_window = self
            .cmvs
            .current_cmvs_start_tu_index()
            .or(cmvs_window_before_completion);
        self.doh_constraint_flag_active_in_window(governing_window)
    }

    /// The base § 7.3.7 / § 7.4.6 DOH constraint-active disjunction (mirror lines 650-657 /
    /// 1316-1320), resolving the activated-global-LCR side against an explicit CMVS-window
    /// start (`None` → no window → no activated global LCR, via
    /// [`Self::activated_global_lcr_in_window`]). The MSDO side is window-independent (the
    /// live last-wins preceding MSDO, [`Self::msdo_substream_max`]; § 7.3.8.2 keeps a non-RAP
    /// MSDO identical to its predecessor). The DOH flag is active iff either source declares
    /// the constraint.
    pub(super) fn doh_constraint_flag_active_in_window(
        &self,
        cmvs_window_start: Option<u64>,
    ) -> bool {
        let msdo_flag = self
            .msdo_substream_max
            .as_ref()
            .is_some_and(|m| m.doh_constraint_flag);
        let lcr_flag = cmvs_window_start.is_some_and(|cmvs_start| {
            self.activated_global_lcr_in_window(cmvs_start)
                .is_some_and(|(_, record)| record.info.doh_constraint_flag)
        });
        msdo_flag || lcr_flag
    }

    /// Checks § 6.6 DOH requirements after temporal-unit membership is final. Only
    /// frame-confirmed activations within the current CMVS count; earlier headers do not.
    pub(super) fn resolve_deferred_doh_constraint(
        &mut self,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if !self.cmvs.committed_inside() {
            return;
        }
        let xlayers = self.frame_confirmed_xlayers_in_current_cmvs();
        for xlayer in xlayers.iter() {
            self.check_doh_constraint_required(xlayer, options, report);
        }
    }

    /// Checks § 6.8.2 against the activated global LCR in the current CMVS. Agreement
    /// requires an MSDO in that window; the LCR DOH requirement also applies without MSDO.
    /// External sequence headers make the in-band association undecidable.
    pub(super) fn resolve_deferred_lcr_msdo_agreement(
        &mut self,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options) {
            return;
        }
        let Some(cmvs_start) = self.cmvs.current_cmvs_start_tu_index() else {
            return;
        };
        self.msdo_agreement_snapshots
            .retain(|snapshot| snapshot.observed_tu_index >= cmvs_start);
        let Some((global_id, global)) = self.activated_global_lcr() else {
            return;
        };
        let global = global.clone();

        let in_window_msdos: Vec<(MultistreamDecoderOperation, ByteOffset)> = self
            .msdo_agreement_snapshots
            .iter()
            .map(|snapshot| (snapshot.msdo, snapshot.offset))
            .collect();
        for (msdo, msdo_offset) in in_window_msdos {
            self.check_lcr_msdo_agreement(global_id, &global, &msdo, msdo_offset, report);
        }

        self.check_lcr_doh_constraint_required(global_id, &global, report);
    }

    /// Checks § 7.3.2 boundary-set identity: an MSDO-less CLK ends the MSDO-only CMVS,
    /// but an activated global LCR in that boundary temporal unit prevents the same end.
    /// Earlier-window or unactivated LCRs do not prove a mismatch; external HLS suppresses it.
    pub(super) fn resolve_deferred_cmvs_boundary(
        &mut self,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options) {
            return;
        }
        if !self.cmvs.last_completed_is_boundary_divergence_candidate() {
            return;
        }
        let Some(substream_max) = self.msdo_substream_max.as_ref() else {
            return;
        };
        let msdo_offset = substream_max.offset;
        let Some(boundary_tu_index) = self.cmvs.last_completed_tu_index() else {
            return;
        };
        let Some((global_id, global)) = self.activated_global_lcr_in_tu(boundary_tu_index) else {
            return;
        };
        let global_offset = global.offset;
        if !self.emitted_cmvs_boundary.insert(msdo_offset) {
            return;
        }
        report.push(
            Diagnostic::error(
                "cmvs/boundary-set-mismatch",
                format!(
                    "§ 7.3.2: a temporal unit begins a new coded video sequence with no OBU_MSDO \
                     but with the activated global layer configuration record {global_id}, so it \
                     ends the coded multistream video sequence under the MSDO-alone boundary rules \
                     yet continues it under the MSDO-plus-global-LCR rules; § 7.3.2 requires the \
                     two boundary sets to be identical in a CMVS containing both an OBU_MSDO and an \
                     activated global LCR",
                ),
            )
            .with_spec_section("7.3.2")
            .with_byte_offset(global_offset),
        );
    }

    /// Checks § 6.4.1 agreement across decidably activated headers within a CMVS.
    /// Before CLK, defer disagreements until membership resolves at temporal-unit completion.
    pub(super) fn check_monotonic_output_order_agreement(
        &mut self,
        xlayer: ExtendedLayerId,
        byte_offset: ByteOffset,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options) {
            return;
        }
        let verdict = self.cmvs.monotonic_verdict();
        if matches!(verdict, MonotonicVerdict::Skip) {
            return;
        }
        let Some((_, general)) = self.agreement_activation_for(xlayer) else {
            return;
        };
        let flag = general.monotonic_output_order_flag;
        let mut disagreements = Vec::new();
        for (idx, active) in self.active_sequence_by_xlayer.iter().enumerate() {
            if active.is_none() {
                continue;
            }
            let Ok(x_u8) = u8::try_from(idx) else {
                continue;
            };
            let other_xlayer = ExtendedLayerId::from_bits(x_u8);
            if other_xlayer == xlayer {
                continue;
            }
            let Some((_, other_general)) = self.agreement_activation_for(other_xlayer) else {
                continue;
            };
            if other_general.monotonic_output_order_flag != flag {
                disagreements.push(
                    Diagnostic::error(
                        "sequence-state/monotonic-output-order-mismatch",
                        format!(
                            "obu_xlayer_id {} activates a sequence header with \
                             monotonic_output_order_flag {} but obu_xlayer_id {} is associated \
                             with monotonic_output_order_flag {} in the same coded multistream \
                             video sequence; all extended layers must agree",
                            xlayer.get(),
                            u8::from(flag),
                            other_xlayer.get(),
                            u8::from(other_general.monotonic_output_order_flag)
                        ),
                    )
                    .with_spec_section("6.4.1")
                    .with_byte_offset(byte_offset),
                );
            }
        }
        for diagnostic in disagreements {
            match verdict {
                MonotonicVerdict::EmitNow => report.push(diagnostic),
                MonotonicVerdict::Defer => self.cmvs.queue_provisional_monotonic(diagnostic),
                MonotonicVerdict::Skip => {}
            }
        }
    }
}
