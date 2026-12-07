// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multistream decoder operation observation and MSDO-scoped checks.

use super::*;

/// Latest MSDO's per-layer § 6.6 PTL ceilings
/// (`docs/spec/av2/1.0.0/06-syntax-structures-semantics.md`).
/// A sequence activated by substream i belongs to sub_xlayer_id[i].
#[derive(Debug, Clone)]
pub(super) struct MsdoSubstreamMax {
    /// Per-layer ceiling indexed by `sub_xlayer_id` (`0..32`). Duplicate sub_xlayer_id values
    /// retain the minimum in each PTL dimension: § 6.6 binds every declaration and requires no uniqueness.
    pub(super) ceilings: [Option<SubStreamCeiling>; 32],
    /// `multistream_doh_constraint_flag` of the recorded MSDO, for the § 6.6
    /// DOH-constraint requirement (`msdo/doh-constraint-required`).
    pub(super) doh_constraint_flag: bool,
    /// Byte offset of the OBU_MSDO that declared these ceilings, for the diagnostic
    /// anchor when the violation is detected at sequence-header activation time.
    ///
    /// The § 6.8.2 MSDO↔global-LCR agreement uses the separate per-MSDO
    /// [`ValidatorContext::msdo_agreement_snapshots`] accumulator (it must evaluate every
    /// MSDO in the CMVS, not just this live last-wins one), so the raw declaration-order
    /// aggregate / observation temporal unit are kept there rather than on this § 6.6 record.
    pub(super) offset: ByteOffset,
}

#[derive(Debug, Clone)]
pub(super) struct MsdoWindowSnapshot {
    pub(super) msdo: MultistreamDecoderOperation,
    pub(super) offset: ByteOffset,
    pub(super) observed_tu_index: u64,
}

#[cfg(test)]
pub(super) use splot_core::hls_state::msdo::MsdoObservation;
pub(super) use splot_core::hls_state::msdo::{
    MsdoObserver, SubStreamCeiling, compute_substream_ceilings,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SubstreamMaxFindingKey {
    pub(super) xlayer: ExtendedLayerId,
    pub(super) seq_header_id: SequenceHeaderId,
    pub(super) cvs_epoch: u64,
    pub(super) ceiling: SubStreamCeiling,
    pub(super) value_space: AnnexAValueSpaceFingerprint,
}

/// § 7.3.8.2 non-RAP MSDO identity, resolved at TU completion because a later
/// CLK/OLK/RAS can make the TU a RAP. Compare full payload fingerprints, not only
/// CMVS key fields. At a RAP, update without comparison; elsewhere compare with
/// the immediately previous MSDO and advance even after a mismatch.
/// Source: docs/spec/av2/1.0.0/07-decoding-process.md § 7.3.8.2.
#[derive(Debug, Default)]
pub(super) struct MsdoIdentityTracker {
    /// Payload fingerprint of the most recent OBU_MSDO resolved into the reference, or
    /// `None` until the first MSDO completes a temporal unit. The "previous OBU_MSDO"
    /// anchor for the next comparison.
    pub(super) previous: Option<u64>,
    /// MSDOs seen in the temporal unit currently being observed, in decode order:
    /// `(payload_fingerprint, offset)`.
    pub(super) current_tu: Vec<(u64, ByteOffset)>,
    /// Whether the temporal unit currently being observed is a § 7.4.1 random access
    /// point (contains a CLK / OLK / RAS OBU). Resolved at temporal-unit completion.
    pub(super) current_tu_is_rap: bool,
}

impl MsdoIdentityTracker {
    /// Buffers one parsed OBU_MSDO's payload fingerprint and offset for the temporal
    /// unit currently being observed (resolved at [`Self::complete_temporal_unit`]).
    pub(super) fn note_msdo(&mut self, fingerprint: u64, offset: ByteOffset) {
        self.current_tu.push((fingerprint, offset));
    }

    /// Marks the temporal unit currently being observed as a § 7.4.1 random access
    /// point (a CLK / OLK / RAS OBU was seen in it).
    pub(super) fn note_random_access_point(&mut self) {
        self.current_tu_is_rap = true;
    }

    /// Resolves the § 7.3.8.2 identity rule for the just-completed temporal unit and
    /// resets the per-temporal-unit working state. Called at each global temporal
    /// delimiter and once at end of stream for the final temporal unit (see
    /// [`ValidatorContext::finish`]).
    pub(super) fn complete_temporal_unit(&mut self, report: &mut ValidationReport) {
        let is_rap = self.current_tu_is_rap;
        for (fingerprint, offset) in std::mem::take(&mut self.current_tu) {
            if !is_rap
                && let Some(previous) = self.previous
                && previous != fingerprint
            {
                report.push(
                    Diagnostic::error(
                        "msdo/non-rap-not-identical",
                        "an OBU_MSDO in a temporal unit that is not a random access point \
                         (it contains no CLK / OLK / RAS OBU, § 7.4.1) differs from the previous \
                         OBU_MSDO; § 7.3.8.2 requires a non-random-access-point OBU_MSDO to be \
                         identical to the previous OBU_MSDO"
                            .to_string(),
                    )
                    .with_spec_section("7.3.8.2")
                    .with_byte_offset(offset),
                );
            }
            self.previous = Some(fingerprint);
        }
        self.current_tu_is_rap = false;
    }
}

impl ValidatorContext {
    pub(super) fn complete_msdo_temporal_unit(&mut self, report: &mut ValidationReport) {
        self.frame_allocations
            .complete_temporal_unit(self.msdo_identity.current_tu_is_rap, report);
        self.msdo_identity.complete_temporal_unit(report);
    }

    /// Parses MSDO, records CMVS/IOP facts, payload identity and per-layer ceilings,
    /// then rechecks already-confirmed activations for MSDO-after-header ordering.
    /// Malformed payloads remain silent here; stateless MSDO syntax checks report them.
    pub(super) fn observe_msdo(
        &mut self,
        obu: &ObuEnvelope<'_>,
        msdo: Option<MultistreamDecoderOperation>,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        self.frame_allocations.note_msdo();
        let Some(msdo) = msdo else {
            return;
        };
        self.frame_allocations.latest = Some(msdo);
        let observation = self.msdo.observe(&msdo);
        self.cmvs.note_msdo(observation);
        self.annex_a_iop.note_msdo(
            msdo.num_streams(),
            msdo.multistream_profile_idc.get(),
            obu.offset,
        );

        self.msdo_identity
            .note_msdo(payload_fingerprint(obu.payload), obu.offset);

        let (ceilings, _) = compute_substream_ceilings(&msdo);
        if !self
            .msdo_agreement_snapshots
            .iter()
            .any(|snapshot| snapshot.offset == obu.offset)
        {
            self.msdo_agreement_snapshots.push(MsdoWindowSnapshot {
                msdo,
                offset: obu.offset,
                observed_tu_index: self.cvs.tu_index,
            });
        }
        self.msdo_substream_max = Some(MsdoSubstreamMax {
            ceilings,
            doh_constraint_flag: msdo.multistream_doh_constraint_flag,
            offset: obu.offset,
        });

        for xlayer in self.frame_confirmed_xlayers.iter() {
            self.check_substream_max_ceilings(xlayer, options, report);
        }
    }

    /// Checks activated sequence PTL against the latest MSDO's § 6.6 ceilings.
    /// Only named substreams with frame-confirmed in-band activations participate;
    /// external sequence declarations suppress the check. Dedup includes CVS epoch,
    /// ceiling and value-space fingerprint so changed declarations re-emit.
    pub(super) fn check_substream_max_ceilings(
        &mut self,
        xlayer: ExtendedLayerId,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options) {
            return;
        }
        if !self.frame_confirmed_xlayers.contains(xlayer) {
            return;
        }
        let Some(substream_max) = self.msdo_substream_max.as_ref() else {
            return;
        };
        let Some(ceiling) = substream_max.ceilings[usize::from(xlayer.get())] else {
            return;
        };
        let msdo_offset = substream_max.offset;
        let Some((seq_header_id, general)) = self.active_general_for(xlayer) else {
            return;
        };
        let anchor = self
            .hls
            .sequence(xlayer, seq_header_id)
            .and_then(|stored| stored.offset)
            .unwrap_or(msdo_offset);
        let epoch = self.cvs.cvs_generation_epoch(xlayer);
        let value_space = annex_a_value_space_fingerprint(&general);
        let key = SubstreamMaxFindingKey {
            xlayer,
            seq_header_id,
            cvs_epoch: epoch,
            ceiling,
            value_space,
        };
        if !self.emitted_substream_max.insert(key) {
            return;
        }

        let profile_idc = general.seq_profile_idc.get();
        let level_idx = general.seq_level_idx.get();
        let tier = u8::from(matches!(general.seq_tier, Tier::High));

        if profile_idc > ceiling.max_profile {
            report.push(
                Diagnostic::error(
                    "msdo/substream-profile-exceeds-max",
                    format!(
                        "the sequence header activated for sub-stream obu_xlayer_id {} has \
                         seq_profile_idc {profile_idc}, exceeding the MSDO's \
                         sub_stream_max_profile {} for that sub-stream (§ 6.6)",
                        xlayer.get(),
                        ceiling.max_profile,
                    ),
                )
                .with_spec_section("6.6")
                .with_byte_offset(anchor),
            );
        }
        if level_idx > ceiling.max_level {
            report.push(
                Diagnostic::error(
                    "msdo/substream-level-exceeds-max",
                    format!(
                        "the sequence header activated for sub-stream obu_xlayer_id {} has \
                         seq_level_idx {level_idx}, exceeding the MSDO's sub_stream_max_level \
                         {} for that sub-stream (§ 6.6)",
                        xlayer.get(),
                        ceiling.max_level,
                    ),
                )
                .with_spec_section("6.6")
                .with_byte_offset(anchor),
            );
        }
        if tier > ceiling.max_tier {
            report.push(
                Diagnostic::error(
                    "msdo/substream-tier-exceeds-max",
                    format!(
                        "the sequence header activated for sub-stream obu_xlayer_id {} has \
                         seq_tier {tier}, exceeding the MSDO's sub_stream_max_tier {} for that \
                         sub-stream (§ 6.6)",
                        xlayer.get(),
                        ceiling.max_tier,
                    ),
                )
                .with_spec_section("6.6")
                .with_byte_offset(anchor),
            );
        }
    }

    /// Checks § 6.6 DOH flag agreement for one frame-confirmed in-band activation.
    /// The caller resolves CMVS membership at TU completion: eager activation-time
    /// checks cannot account for a later MSDO-less CLK ending the CMVS or a same-id
    /// CLK beginning one without reactivation. External sequence declarations
    /// suppress the check; dedup is per layer/header/CVS epoch.
    pub(super) fn check_doh_constraint_required(
        &mut self,
        xlayer: ExtendedLayerId,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options) {
            return;
        }
        if !self.frame_confirmed_xlayers.contains(xlayer) {
            return;
        }
        let Some(substream_max) = self.msdo_substream_max.as_ref() else {
            return;
        };
        let msdo_offset = substream_max.offset;
        if substream_max.doh_constraint_flag {
            return;
        }
        let Some((seq_header_id, general)) = self.active_general_for(xlayer) else {
            return;
        };
        if general.monotonic_output_order_flag {
            return;
        }
        let epoch = self.cvs.cvs_generation_epoch(xlayer);
        if !self
            .emitted_doh_constraint
            .insert((xlayer, seq_header_id, epoch))
        {
            return;
        }
        report.push(
            Diagnostic::error(
                "msdo/doh-constraint-required",
                format!(
                    "the sequence header activated for extended layer {} has \
                     monotonic_output_order_flag == 0 inside a coded multistream video sequence, \
                     but the MSDO's multistream_doh_constraint_flag == 0; § 6.6 requires \
                     multistream_doh_constraint_flag == 1 when any activated sequence header has \
                     monotonic_output_order_flag == 0",
                    xlayer.get(),
                ),
            )
            .with_spec_section("6.6")
            .with_byte_offset(msdo_offset),
        );
    }
}
