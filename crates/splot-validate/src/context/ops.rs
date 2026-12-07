// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Operating-point-set availability and semantics checks.

use super::*;

pub(super) use splot_core::hls_state::ops::{
    OpsExplicitEntry, OpsStore, OpsViolation, ops_explicit_entries, validate_ops_semantics,
};

#[derive(Debug, Clone)]
pub(super) struct OperatingPointSetRecord {
    pub(super) ops_id: u8,
    pub(super) ops_cnt: u8,
    pub(super) offset: Option<ByteOffset>,
    pub(super) explicit_entries: Vec<OpsExplicitEntry>,
}

pub(super) type OpsAvailabilityStore = OpsStore<OperatingPointSetRecord>;

impl ValidatorContext {
    /// Observes an operating point set OBU: emits the locally-checkable § 6.10
    /// conformance diagnostics and then applies the § 6.10.1 reset/update semantics to
    /// the active OPS state. The local checks run against the *prior* OPS state (before
    /// this OBU is applied) so cross-OPS inheritance references resolve correctly.
    /// Acting is gated on a successful parse and a valid § 5.2.1 extensible tail.
    pub(super) fn observe_operating_point_set(
        &mut self,
        obu: &ObuEnvelope<'_>,
        ops: &OperatingPointSet,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        self.check_operating_point_set_semantics(obu, ops, report);

        check_ops_level_tier_value_space(obu, ops, report);

        self.check_ops_buffer_delay_sums(obu, ops, options, report);

        let explicit_entries = ops_explicit_entries(ops);
        self.check_ops_entries_against_active(
            obu.offset,
            ops.ops_id,
            &explicit_entries,
            options,
            report,
        );

        let defines = ops.ops_cnt > 0;
        self.ops.apply(
            ops.xlayer_id,
            ops.ops_id,
            ops.reset_flag,
            defines.then_some(OperatingPointSetRecord {
                ops_id: ops.ops_id,
                ops_cnt: ops.ops_cnt,
                offset: Some(obu.offset),
                explicit_entries,
            }),
        );
        if defines {
            self.rap_replay.note_resend(
                RapHlsKey::OperatingPointSet {
                    xlayer: ops.xlayer_id.get(),
                    ops_id: ops.ops_id,
                },
                obu.header.extended_layer_id,
            );
        }
    }
    pub(super) fn check_operating_point_set_semantics(
        &self,
        obu: &ObuEnvelope<'_>,
        ops: &OperatingPointSet,
        report: &mut ValidationReport,
    ) {
        validate_ops_semantics(
            ops,
            true,
            |ref_id| self.ops.get(ops.xlayer_id, ref_id).map(|r| r.ops_cnt),
            |violation| {
                let (id, section, message) = match violation {
                    OpsViolation::LocalReservedBits { xlayer_id, bits } => (
                        "ops/local-reserved-bits-nonzero",
                        "6.10.2",
                        format!(
                            "local operating point set for obu_xlayer_id {xlayer_id} has \
                             ops_reserved_2bits {bits}, which must be 0"
                        ),
                    ),
                    OpsViolation::ReservedMlayerInfoIdc { ops_id } => (
                        "ops/mlayer-info-idc-reserved",
                        "6.10.2",
                        format!(
                            "global operating point set {ops_id} has ops_mlayer_info_idc == 3, \
                             which is reserved"
                        ),
                    ),
                    OpsViolation::PayloadSizeMismatch {
                        ops_id,
                        payload_index,
                        declared,
                        computed,
                    } => (
                        "ops/payload-size-mismatch",
                        "6.10.2",
                        format!(
                            "ops_data_size declares {declared} byte(s) for OPS {ops_id} payload \
                             index {payload_index}, but {computed} byte(s) were parsed"
                        ),
                    ),
                    OpsViolation::PtlReservedBits {
                        ops_id,
                        payload_index,
                        xlayer_id,
                        bits,
                    } => (
                        "ops/ptl-reserved-bits-nonzero",
                        "6.10.4",
                        format!(
                            "ops_ptl_reserved_2bits is {bits} for OPS {ops_id} payload index \
                             {payload_index} extended layer {xlayer_id}, which must be 0"
                        ),
                    ),
                    OpsViolation::InheritedOpIndexOutOfRange {
                        ops_id,
                        xlayer_id,
                        ref_ops_id,
                        ref_op_index,
                        ..
                    } => (
                        "ops/inherited-op-index-out-of-range",
                        "6.10.2",
                        format!(
                            "OPS {ops_id} payload extended layer {xlayer_id} inherits from \
                             ops_embedded_ops_id {ref_ops_id} ops_embedded_op_index \
                             {ref_op_index}, which is out of range for the referenced operating \
                             point set"
                        ),
                    ),
                };
                report.push(
                    Diagnostic::error(id, message)
                        .with_spec_section(section)
                        .with_byte_offset(obu.offset),
                );
            },
        );
    }

    /// Checks explicitly signalled OPS maps against the sequence header activated
    /// for each entry's extended layer (AV2 § 6.10.7): for any included embedded
    /// layer `cMId` with `MLayerDependencyMap[cMId][rMId] == 1`, embedded layer
    /// `rMId` must also be included, and likewise per temporal-layer map under
    /// `TLayerDependencyMap`. An entry whose extended layer has no decidable
    /// activated in-band sequence header is skipped (the maps are never
    /// fabricated or guessed; see `agreement_activation_for`), the whole check
    /// is suppressed when external HLS declares any sequence header, and the
    /// [`DependencyFindingKey`] dedup makes activation-time re-checks
    /// idempotent.
    pub(super) fn check_ops_entries_against_active(
        &mut self,
        ops_offset: ByteOffset,
        ops_id: u8,
        entries: &[OpsExplicitEntry],
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options) {
            return;
        }
        for entry in entries {
            let Some((seq_header_id, general)) = self.agreement_activation_for(entry.xlayer_id)
            else {
                continue;
            };

            if let Some((curr, reference)) =
                mlayer_closure_violation(entry.info.mlayer_map, general.mlayer_dependency_map)
            {
                let key = DependencyFindingKey::Ops {
                    ops_offset,
                    payload_index: entry.payload_index,
                    entry_xlayer: entry.xlayer_id,
                    seq_header_id,
                    map: DependencyMapKind::Mlayer,
                };
                if self.emitted_dependency_findings.insert(key) {
                    report.push(
                        Diagnostic::error(
                            "ops/mlayer-dependency-missing",
                            format!(
                                "OPS {ops_id} operating point {} for extended layer {} includes \
                                 embedded layer {curr} but not embedded layer {reference}, which \
                                 the activated sequence header {}'s \
                                 MLayerDependencyMap[{curr}][{reference}] requires",
                                entry.payload_index,
                                entry.xlayer_id.get(),
                                seq_header_id.get(),
                            ),
                        )
                        .with_spec_section("6.10.7")
                        .with_byte_offset(ops_offset),
                    );
                }
            }

            for &(mlayer, tlayer_mask) in &entry.info.tlayer_maps {
                let Some((curr, reference)) =
                    tlayer_closure_violation(mlayer, tlayer_mask, &general.tlayer_dependency_map)
                else {
                    continue;
                };
                let key = DependencyFindingKey::Ops {
                    ops_offset,
                    payload_index: entry.payload_index,
                    entry_xlayer: entry.xlayer_id,
                    seq_header_id,
                    map: DependencyMapKind::Tlayer { mlayer },
                };
                if self.emitted_dependency_findings.insert(key) {
                    report.push(
                        Diagnostic::error(
                            "ops/tlayer-dependency-missing",
                            format!(
                                "OPS {ops_id} operating point {} for extended layer {} includes \
                                 temporal layer {curr} of embedded layer {mlayer} but not \
                                 temporal layer {reference}, which the activated sequence header \
                                 {}'s TLayerDependencyMap[{mlayer}][{curr}][{reference}] requires",
                                entry.payload_index,
                                entry.xlayer_id.get(),
                                seq_header_id.get(),
                            ),
                        )
                        .with_spec_section("6.10.7")
                        .with_byte_offset(ops_offset),
                    );
                }
            }
        }
    }
}
