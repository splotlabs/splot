// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! LCR, OPS, MSDO, and CMVS stateful layer checks.

use splot_core::hls_state::msdo::{MsdoLcrViolation, check_msdo_global_lcr_agreement};

use super::*;

#[derive(Debug, Clone)]
pub(super) struct GlobalLcrRecord {
    pub(super) info: std::sync::Arc<LcrGlobalInfo>,
    pub(super) offset: ByteOffset,
    pub(super) observed_tu_index: u64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct LcrLayerDetails {
    pub(super) maps: Option<(
        splot_core::headers::layer_config_record::LcrEmbeddedLayerInfo,
        ByteOffset,
    )>,
    pub(super) ptl: Option<(
        splot_core::headers::layer_config_record::LcrSeqProfileTierLevelInfo,
        ByteOffset,
    )>,
    pub(super) rep_info: Option<(LcrRepInfo, ByteOffset)>,
}

#[derive(Debug)]
pub(super) struct LcrAssociation {
    pub(super) lcr_is_global: bool,
    pub(super) lcr_id: u8,
    pub(super) global_reference: Option<u8>,
    pub(super) global_record: Option<GlobalLcrRecord>,
    pub(super) details: LcrLayerDetails,
}

pub(super) use splot_core::hls_state::ops::{mlayer_closure_violation, tlayer_closure_violation};

fn pack_lcr_key(
    x: ExtendedLayerId,
    seq: SequenceHeaderId,
    is_global: bool,
    lcr_id: u8,
    tag: u8,
) -> u64 {
    u64::from_le_bytes([
        x.get(),
        seq.get(),
        u8::from(is_global),
        lcr_id,
        tag,
        0,
        0,
        0,
    ])
}

fn pack_seq_tag(x: ExtendedLayerId, seq: SequenceHeaderId) -> u64 {
    u64::from(x.get()) | (u64::from(seq.get()) << 8)
}

impl ValidatorContext {
    pub(super) fn observe_layer_config_record(
        &mut self,
        obu: &ObuEnvelope<'_>,
        record: &LayerConfigurationRecord,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let (xlayer, off) = (obu.header.extended_layer_id, obu.offset);
        let decidable = !options.has_external_hls();
        match record {
            LayerConfigurationRecord::Global(info) => {
                let gid = info.global_config_record_id;
                self.cmvs.note_global_lcr_present();
                self.annex_a_iop.note_global_lcr(off);
                self.hls.record_global_lcr(gid, info.xlayer_map);
                self.rap_replay.note_resend(
                    RapHlsKey::LayerConfigurationRecord {
                        xlayer: GLOBAL_XLAYER_ID.get(),
                        id: gid,
                    },
                    xlayer,
                );
                if let Some(slot) = self.global_lcr_records.get_mut(usize::from(gid)) {
                    *slot = Some(GlobalLcrRecord {
                        info: std::sync::Arc::new(info.clone()),
                        offset: off,
                        observed_tu_index: self.cvs.tu_index,
                    });
                }
                self.hls.clear_global_lcr_details(gid);
                for ptl in &info.seq_ptl_infos {
                    let key = (gid, ExtendedLayerId::from_bits(ptl.xlayer_id));
                    self.hls.global_lcr_details.entry(key).or_default().ptl = Some((*ptl, off));
                }
                for payload in &info.payloads {
                    let key = (gid, ExtendedLayerId::from_bits(payload.xlayer_id));
                    let entry = self.hls.global_lcr_details.entry(key).or_default();
                    if let Some(emb) = &payload.xlayer_info.embedded_layer_info {
                        entry.maps = Some((emb.clone(), off));
                    }
                    if let Some(rep) = &payload.xlayer_info.rep_info {
                        entry.rep_info = Some((*rep, off));
                    }
                }
            }
            LayerConfigurationRecord::Local(info) => {
                self.annex_a_iop.note_local_lcr();
                if info.global_id != 0 {
                    if self.hls.global_lcr_xlayer_map(info.global_id).is_some() {
                        self.note_rap_reference(
                            RapHlsKey::LayerConfigurationRecord {
                                xlayer: GLOBAL_XLAYER_ID.get(),
                                id: info.global_id,
                            },
                            xlayer,
                            off,
                        );
                    } else if decidable {
                        emit_err!(report, off, "lcr/global-lcr-unavailable", "7.3.8.3"; "local layer configuration record for obu_xlayer_id {} references lcr_global_id {}, but no global layer configuration record with that id is available in-band (external HLS is disabled)", xlayer.get(), info.global_id);
                    }
                }
                if let Some(atlas_id) = info.local_atlas_id {
                    if self.hls.has_local_atlas(xlayer, atlas_id) {
                        self.note_rap_reference(
                            RapHlsKey::Atlas {
                                xlayer: xlayer.get(),
                                id: atlas_id,
                            },
                            xlayer,
                            off,
                        );
                    } else if decidable {
                        emit_err!(report, off, "atlas/local-atlas-unavailable", "7.3.8.4"; "local layer configuration record for obu_xlayer_id {} references lcr_local_atlas_id {}, but no local atlas segment OBU with that id is available in-band for that extended layer (external HLS is disabled)", xlayer.get(), atlas_id);
                    }
                }
                self.hls
                    .record_local_lcr(xlayer, info.local_id, info.global_id);
                self.rap_replay.note_resend(
                    RapHlsKey::LayerConfigurationRecord {
                        xlayer: xlayer.get(),
                        id: info.local_id,
                    },
                    xlayer,
                );
                self.hls.clear_local_lcr_details(xlayer, info.local_id);
                let details = LcrLayerDetails {
                    maps: info
                        .xlayer_info
                        .embedded_layer_info
                        .clone()
                        .map(|e| (e, off)),
                    ptl: info.seq_ptl_info.map(|p| (p, off)),
                    rep_info: info.xlayer_info.rep_info.map(|r| (r, off)),
                };
                if details.maps.is_some() || details.ptl.is_some() || details.rep_info.is_some() {
                    self.hls
                        .local_lcr_details
                        .insert((xlayer, info.local_id), details);
                }
            }
            _ => {}
        }
    }

    pub(super) fn check_seq_lcr_reference(
        &self,
        obu: &ObuEnvelope<'_>,
        seq_lcr_id: u8,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let xlayer = obu.header.extended_layer_id;
        if seq_lcr_id == 0 || self.hls.has_local_lcr(xlayer, seq_lcr_id) {
            return;
        }
        if let Some(xlayer_map) = self.hls.global_lcr_xlayer_map(seq_lcr_id) {
            let bit = xlayer.get();
            if !options.has_external_hls() && bit < 31 && xlayer_map & (1u32 << bit) == 0 {
                emit_err!(report, obu.offset, "lcr/global-xlayer-map-missing-xlayer", "6.4.1"; "sequence header for obu_xlayer_id {bit} references global layer configuration record {seq_lcr_id} via seq_lcr_id, but that xlayer is not set in its lcr_xlayer_map (0x{xlayer_map:08x})");
            }
            return;
        }
        if !options.has_external_hls() {
            emit_err!(report, obu.offset, "hls/unavailable-layer-configuration-record", "7.3.8.3"; "sequence header references seq_lcr_id {seq_lcr_id}, but no local layer configuration record in obu_xlayer_id {} and no global layer configuration record with that id is available in-band (external HLS is disabled)", xlayer.get());
        }
    }
}

#[derive(Debug)]
pub(super) struct ActiveGlobalLcrReference {
    activation_tu: u64,
    id: Option<u8>,
    direct_offset: Option<ByteOffset>,
}

impl ValidatorContext {
    fn activated_global_lcr_where(
        &self,
        accept: impl Fn(ExtendedLayerId, &GlobalLcrRecord) -> bool,
    ) -> Option<(u8, &GlobalLcrRecord)> {
        for xlayer in self.frame_confirmed_xlayers.iter() {
            let Some((seq_id, _)) = self.agreement_activation_for(xlayer) else {
                continue;
            };
            let Some(assoc) = self.lcr_associations.get(&(xlayer, seq_id)) else {
                continue;
            };
            if assoc.lcr_is_global
                && let Some(rec) = assoc.global_record.as_ref()
                && accept(xlayer, rec)
            {
                return Some((assoc.lcr_id, rec));
            }
        }
        None
    }

    pub(super) fn activate_global_lcr_reference(
        &mut self,
        xlayer: ExtendedLayerId,
        sequence: SequenceHeaderId,
    ) {
        self.global_lcr_keys_in_tu |= 1 << xlayer.get();
        let assoc = self.lcr_associations.get(&(xlayer, sequence));
        self.active_global_lcr_references[usize::from(xlayer.get())] =
            Some(ActiveGlobalLcrReference {
                activation_tu: self.cvs.tu_index,
                id: assoc.and_then(|a| a.global_reference),
                direct_offset: assoc
                    .and_then(|a| a.global_record.as_ref())
                    .map(|r| r.offset),
            });
    }

    pub(super) fn resolve_global_lcr_group_agreement(
        &mut self,
        completed_tu: u64,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let key_layers = core::mem::take(&mut self.global_lcr_keys_in_tu);
        let Some(facts) = self.cmvs.last_completed else {
            return;
        };
        if options.has_external_hls() {
            return;
        }
        let activates_global = key_layers != 0
            && self
                .active_global_lcr_references
                .iter()
                .flatten()
                .any(|a| a.activation_tu == completed_tu && a.direct_offset.is_some());
        let msdo_start = self
            .cmvs
            .current_cmvs_start_tu_index()
            .filter(|_| self.cmvs.committed_inside());
        if facts.has_clk && !facts.msdo_present && !activates_global {
            self.global_lcr_group_start = None;
            self.global_lcr_group_mismatches = 0;
            return;
        }
        if facts.was_inside_before && msdo_start == Some(completed_tu) {
            self.global_lcr_group_start = activates_global.then_some(completed_tu);
            self.global_lcr_group_mismatches = 0;
        }
        if activates_global && self.global_lcr_group_start.is_none() {
            self.global_lcr_group_start = Some(msdo_start.unwrap_or(completed_tu));
        }
        let Some(start) = self.global_lcr_group_start else {
            return;
        };
        if key_layers == 0 && !facts.msdo_present {
            return;
        }
        let declared = self
            .msdo_substream_max
            .as_ref()
            .filter(|_| self.cmvs.state == CmvsState::Inside);
        let active_in_group = self
            .active_global_lcr_references
            .iter()
            .zip(0u8..)
            .filter_map(|(a, x)| {
                let a = a.as_ref()?;
                (a.activation_tu >= start
                    && declared.is_none_or(|m| m.ceilings[usize::from(x)].is_some()))
                .then_some((x, a))
            });
        let Some((expected, offset)) = active_in_group
            .clone()
            .find_map(|(_, a)| a.id.zip(a.direct_offset))
        else {
            return;
        };
        let mut mismatches = 0;
        for (xlayer, active) in active_in_group {
            if active.id == Some(expected) {
                continue;
            }
            let bit = 1 << xlayer;
            mismatches |= bit;
            if self.global_lcr_group_mismatches & bit != 0 {
                continue;
            }
            let observed = active
                .id
                .map_or_else(|| "none".to_owned(), |id| id.to_string());
            emit_err!(report, offset, "lcr/global-reference-mismatch", "6.8.2"; "Extended layer {xlayer} references global LCR {observed}. Expected global LCR {expected}.");
        }
        self.global_lcr_group_mismatches = mismatches;
    }

    fn check_lcr_msdo_agreement(
        emitted_once: &mut ReportedChecks,
        global_id: u8,
        global: &GlobalLcrRecord,
        msdo: &MultistreamDecoderOperation,
        msdo_offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        check_msdo_global_lcr_agreement(msdo, &global.info, |violation| {
            let (rule_id, field, msg) = match violation {
                MsdoLcrViolation::StreamCountMismatch {
                    msdo_count,
                    lcr_count,
                } => (
                    "lcr/msdo-stream-count-mismatch",
                    0,
                    format!(
                        "§ 6.8.2: the OBU_MSDO declares num_streams_minus_2 + 2 = {msdo_count} but the activated global layer configuration record {global_id} has LcrMaxNumXLayerCount = {lcr_count} (the set-bit count of lcr_xlayer_map); they must be equal"
                    ),
                ),
                MsdoLcrViolation::SubXLayerNotInLcr { sub_xlayer_id } => (
                    "lcr/msdo-sub-xlayer-not-in-lcr",
                    u32::from(sub_xlayer_id),
                    format!(
                        "§ 6.8.2: the OBU_MSDO names sub_xlayer_id {sub_xlayer_id} but it is not a set bit of the activated global layer configuration record {global_id}'s lcr_xlayer_map (LcrXLayerID[]); every sub_xlayer_id must be in LcrXLayerID[]"
                    ),
                ),
                MsdoLcrViolation::DohFlagMismatch { msdo: m, lcr: l } => (
                    "lcr/msdo-doh-flag-mismatch",
                    0,
                    format!(
                        "§ 6.8.2: multistream_doh_constraint_flag ({}) differs from the activated global layer configuration record {global_id}'s lcr_doh_constraint_flag ({}); they must be equal",
                        u8::from(m),
                        u8::from(l)
                    ),
                ),
                MsdoLcrViolation::AggregateConfigProfileMismatch {
                    profile_idc,
                    config_idc,
                } => (
                    "lcr/msdo-aggregate-mismatch",
                    100,
                    format!(
                        "§ 6.8.2: multistream_profile_idc ({profile_idc}) is not consistent with the activated global layer configuration record {global_id}'s lcr_config_idc ({config_idc}) per Annex A.3 Table A.6"
                    ),
                ),
                MsdoLcrViolation::AggregateInteropMismatch { iop, max_interop } => (
                    "lcr/msdo-aggregate-mismatch",
                    101,
                    format!(
                        "§ 6.8.2: the interoperability point ({iop}) of multistream_profile_idc ({}) per Annex A.2 Table A.1 differs from the activated global layer configuration record {global_id}'s lcr_max_interop ({max_interop})",
                        msdo.multistream_profile_idc.get()
                    ),
                ),
                MsdoLcrViolation::AggregateLevelMismatch { msdo: m, lcr: l } => (
                    "lcr/msdo-aggregate-mismatch",
                    102,
                    format!(
                        "§ 6.8.2: multistream_level_idx ({m}) differs from the activated global layer configuration record {global_id}'s lcr_aggregate_level_idx ({l})"
                    ),
                ),
                MsdoLcrViolation::AggregateTierMismatch { msdo: m, lcr: l } => (
                    "lcr/msdo-aggregate-mismatch",
                    103,
                    format!(
                        "§ 6.8.2: multistream_tier ({m}) differs from the activated global layer configuration record {global_id}'s lcr_max_tier_flag ({})",
                        u8::from(l)
                    ),
                ),
                MsdoLcrViolation::SubStreamPtlMissing { .. } => return,
                MsdoLcrViolation::SubStreamPtlMismatch {
                    sub_index,
                    sub_xlayer_id,
                    ..
                } => {
                    let Some(sub) = msdo.sub_streams().get(sub_index) else {
                        return;
                    };
                    let Some(ptl) = global
                        .info
                        .seq_ptl_infos
                        .iter()
                        .find(|p| p.xlayer_id == sub_xlayer_id)
                    else {
                        return;
                    };
                    (
                        "lcr/msdo-substream-ptl-mismatch",
                        u32::from(sub_xlayer_id),
                        format!(
                            "§ 6.8.2: for sub_xlayer_id {sub_xlayer_id}, the OBU_MSDO's (sub_stream_max_profile, sub_stream_max_level, sub_stream_max_tier) = ({}, {}, {}) must equal the activated global layer configuration record {global_id}'s (lcr_seq_profile_idc, lcr_max_level_idx, lcr_tier_flag) = ({}, {}, {})",
                            sub.sub_stream_max_profile,
                            sub.sub_stream_max_level,
                            sub.sub_stream_max_tier,
                            ptl.seq_profile_idc.get(),
                            ptl.max_level_idx,
                            u8::from(ptl.tier_flag)
                        ),
                    )
                }
            };
            Self::push_lcr_agreement(
                emitted_once,
                rule_id,
                (global_id, global),
                msdo_offset,
                field,
                msg,
                report,
            );
        });
    }

    fn check_lcr_doh_constraint_required(
        &mut self,
        global_id: u8,
        global: &GlobalLcrRecord,
        report: &mut ValidationReport,
    ) {
        if global.info.doh_constraint_flag {
            return;
        }
        for xlayer in self.frame_confirmed_xlayers_in_current_cmvs().iter() {
            let Some((seq_id, general)) = self.active_general_for(xlayer) else {
                continue;
            };
            if general.monotonic_output_order_flag {
                continue;
            }
            let anchor = self
                .hls
                .sequence(xlayer, seq_id)
                .and_then(|s| s.offset)
                .unwrap_or(global.offset);
            let x = xlayer.get();
            Self::push_lcr_agreement(
                &mut self.emitted_once,
                "lcr/doh-constraint-required",
                (global_id, global),
                anchor,
                u32::from(x),
                format!(
                    "§ 6.8.2: the sequence header activated for extended layer {x} has monotonic_output_order_flag == 0 inside a coded multistream video sequence, but the activated global layer configuration record {global_id}'s lcr_doh_constraint_flag == 0; § 6.8.2 requires lcr_doh_constraint_flag == 1 when any activated sequence header has monotonic_output_order_flag == 0"
                ),
                report,
            );
        }
    }

    fn push_lcr_agreement(
        emitted_once: &mut ReportedChecks,
        rule_id: &'static str,
        (global_id, global): (u8, &GlobalLcrRecord),
        anchor: ByteOffset,
        field: u32,
        message: String,
        report: &mut ValidationReport,
    ) {
        if emitted_once.insert((
            rule_id,
            u64::from(global_id) | (u64::from(field) << 8),
            anchor.get(),
            global.offset.get(),
            0,
        )) {
            report.err(rule_id, "6.8.2", anchor, message);
        }
    }

    pub(super) fn snapshot_lcr_association(
        &mut self,
        xlayer: ExtendedLayerId,
        seq_header_id: SequenceHeaderId,
        seq_lcr_id: u8,
    ) {
        let key = (xlayer, seq_header_id);
        let association = if seq_lcr_id == 0 {
            None
        } else if self.hls.has_local_lcr(xlayer, seq_lcr_id) {
            Some(LcrAssociation {
                lcr_is_global: false,
                lcr_id: seq_lcr_id,
                global_reference: self
                    .hls
                    .local_lcr_parents
                    .get(&(xlayer, seq_lcr_id))
                    .copied()
                    .filter(|&id| id != 0),
                global_record: None,
                details: self
                    .hls
                    .local_lcr_details
                    .get(&(xlayer, seq_lcr_id))
                    .cloned()
                    .unwrap_or_default(),
            })
        } else if self.hls.global_lcr_xlayer_map(seq_lcr_id).is_some() {
            Some(LcrAssociation {
                lcr_is_global: true,
                lcr_id: seq_lcr_id,
                global_reference: Some(seq_lcr_id),
                global_record: self
                    .global_lcr_records
                    .get(usize::from(seq_lcr_id))
                    .and_then(Option::as_ref)
                    .cloned(),
                details: self
                    .hls
                    .global_lcr_details
                    .get(&(seq_lcr_id, xlayer))
                    .cloned()
                    .unwrap_or_default(),
            })
        } else {
            None
        };
        if let Some(assoc) = association {
            self.lcr_associations.insert(key, assoc);
        } else {
            self.lcr_associations.remove(&key);
        }
    }

    pub(super) fn check_activated_lcr_against_sequence(
        &mut self,
        xlayer: ExtendedLayerId,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if options.has_external_hls() {
            return;
        }
        let Some((seq_id, general)) = self.frame_confirmed_activation_for(xlayer) else {
            return;
        };
        let Some(assoc) = self.lcr_associations.get(&(xlayer, seq_id)) else {
            return;
        };
        let (is_global, lcr_id) = (assoc.lcr_is_global, assoc.lcr_id);
        let scope = if is_global { "global" } else { "local" };
        let (x, sid) = (xlayer.get(), seq_id.get());
        let (hw, hh) = (
            general.max_frame_width.get(),
            general.max_frame_height.get(),
        );
        if let Some((ref maps, off)) = assoc.details.maps {
            let seq_tag = pack_seq_tag(xlayer, seq_id);
            let base_key = pack_lcr_key(xlayer, seq_id, is_global, lcr_id, 0);
            if let Some((c, r)) =
                mlayer_closure_violation(maps.mlayer_map, general.mlayer_dependency_map)
                && self.dep_emitted.entry(seq_tag).or_default().insert((
                    "dep_lcr_m",
                    base_key,
                    off.get(),
                    0,
                ))
            {
                emit_err!(report, off, "lcr/mlayer-dependency-missing", "6.8.9"; "activated {scope} layer configuration record {lcr_id} includes embedded layer {c} but not embedded layer {r} for extended layer {x}, which the activated sequence header {sid}'s MLayerDependencyMap[{c}][{r}] requires");
            }
            for layer in &maps.layers {
                let m = layer.mlayer_index;
                if let Some((c, r)) =
                    tlayer_closure_violation(m, layer.tlayer_map, &general.tlayer_dependency_map)
                    && self.dep_emitted.entry(seq_tag).or_default().insert((
                        "dep_lcr_t",
                        base_key,
                        off.get(),
                        u64::from(m),
                    ))
                {
                    emit_err!(report, off, "lcr/tlayer-dependency-missing", "6.8.9"; "activated {scope} layer configuration record {lcr_id} includes temporal layer {c} of embedded layer {m} but not temporal layer {r} for extended layer {x}, which the activated sequence header {sid}'s TLayerDependencyMap[{m}][{c}][{r}] requires");
                }
                for (is_w, val, max, dim) in [
                    (true, layer.max_expected_width, hw, "width"),
                    (false, layer.max_expected_height, hh, "height"),
                ] {
                    if let Some(v) = val
                        && v > max
                        && self.emitted_once.insert((
                            "lcr/max-expected-dims-exceed-sequence-max",
                            pack_lcr_key(xlayer, seq_id, is_global, lcr_id, m * 2 + u8::from(is_w)),
                            off.get(),
                            u64::from(v),
                            u64::from(max),
                        ))
                    {
                        emit_err!(report, off, "lcr/max-expected-dims-exceed-sequence-max", "6.8.9"; "activated {scope} layer configuration record {lcr_id}'s expected dimension for extended layer {x} exceeds the maximum from sequence header {sid} activated for that layer: lcr_max_expected_{dim}[{m}] {v} > max_frame_{dim}_minus_1 + 1 = {max} (§ 6.8.9)");
                    }
                }
            }
        }
        if let Some((ptl, off)) = assoc.details.ptl {
            let checks = [
                (
                    0u8,
                    "lcr/ptl-profile-exceeds-max",
                    u32::from(general.seq_profile_idc.get()),
                    u32::from(ptl.seq_profile_idc.get()),
                    "seq_profile_idc",
                    "lcr_seq_profile_idc",
                ),
                (
                    1,
                    "lcr/ptl-level-exceeds-max",
                    u32::from(general.seq_level_idx.get()),
                    u32::from(ptl.max_level_idx),
                    "seq_level_idx",
                    "lcr_max_level_idx",
                ),
                (
                    2,
                    "lcr/ptl-tier-exceeds-max",
                    u32::from(matches!(general.seq_tier, Tier::High)),
                    u32::from(ptl.tier_flag),
                    "seq_tier",
                    "lcr_tier_flag",
                ),
                (
                    3,
                    "lcr/ptl-mlayer-count-exceeds-max",
                    u32::from(general.seq_max_mlayer_count.get()),
                    u32::from(ptl.max_mlayer_count),
                    "seq_max_mlayer_cnt_minus_1 + 1",
                    "lcr_max_mlayer_count",
                ),
            ];
            for (field, rule_id, hv, lmax, hname, lname) in checks {
                if hv > lmax
                    && self.emitted_once.insert((
                        rule_id,
                        pack_lcr_key(xlayer, seq_id, is_global, lcr_id, field),
                        off.get(),
                        u64::from(lmax),
                        u64::from(hv),
                    ))
                {
                    emit_err!(report, off, rule_id, "6.8.5"; "sequence header {sid} activated for extended layer {x} has {hname} {hv}, exceeding the activated {scope} layer configuration record {lcr_id}'s {lname}[{x}] = {lmax} (§ 6.8.5)");
                }
            }
        }
        if let Some((ref rep, off)) = assoc.details.rep_info {
            let mut emit = |field: u8, lv: u32, hv: u32, fragment: std::fmt::Arguments<'_>| {
                if lv != hv
                    && self.emitted_once.insert((
                        "lcr/rep-info-mismatch",
                        pack_lcr_key(xlayer, seq_id, is_global, lcr_id, field),
                        off.get(),
                        u64::from(lv),
                        u64::from(hv),
                    ))
                {
                    emit_err!(report, off, "lcr/rep-info-mismatch", "6.8.8"; "activated {scope} layer configuration record {lcr_id}'s rep info for extended layer {x} disagrees with sequence header {sid} activated for that layer: {fragment} (§ 6.8.8)");
                }
            };
            for (field, lv, hv, dim) in [
                (0, rep.max_pic_width, hw, "width"),
                (1, rep.max_pic_height, hh, "height"),
            ] {
                emit(
                    field,
                    lv,
                    hv,
                    format_args!("lcr_max_pic_{dim} {lv} != max_frame_{dim}_minus_1 + 1 = {hv}"),
                );
            }
            if let Some(fmt) = rep.format_info {
                for (field, lv, hv, name) in [
                    (
                        2,
                        fmt.bit_depth_idc,
                        u32::from(general.bit_depth_idc.get()),
                        "bit_depth_idc",
                    ),
                    (
                        3,
                        fmt.chroma_format_idc,
                        u32::from(general.chroma_format_idc.get()),
                        "chroma_format_idc",
                    ),
                ] {
                    emit(
                        field,
                        lv,
                        hv,
                        format_args!("lcr_{name} {lv} != {name} {hv}"),
                    );
                }
            }
            let (lcp, hcp) = (
                u32::from(rep.cropping_window.is_some()),
                u32::from(general.seq_cropping_window_present_flag),
            );
            emit(
                4,
                lcp,
                hcp,
                format_args!(
                    "lcr_cropping_window_present_flag {lcp} != seq_cropping_window_present_flag {hcp}"
                ),
            );
            if let Some(lcr) = rep.cropping_window {
                let c = general.cropping_window;
                for (field, lv, hv, name) in [
                    (5, lcr.left, c.left, "left"),
                    (6, lcr.right, c.right, "right"),
                    (7, lcr.top, c.top, "top"),
                    (8, lcr.bottom, c.bottom, "bottom"),
                ] {
                    emit(
                        field,
                        lv,
                        hv,
                        format_args!(
                            "lcr_cropping_win_{name}_offset {lv} != seq_cropping_win_{name}_offset {hv}"
                        ),
                    );
                }
            }
        }
    }
}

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
        if !external_declares_sequence_header(options) {
            for entry in &explicit_entries {
                if let Some((id, general)) = self.agreement_activation_for(entry.xlayer_id) {
                    Self::check_ops_entry(
                        &mut self.dep_emitted,
                        obu.offset,
                        ops.ops_id,
                        entry,
                        id,
                        &general,
                        report,
                    );
                }
            }
        }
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
        let off = obu.offset;
        validate_ops_semantics(
            ops,
            true,
            |ref_id| self.ops.get(ops.xlayer_id, ref_id).map(|r| r.ops_cnt),
            |v| match v {
                OpsViolation::LocalReservedBits { xlayer_id, bits } => {
                    emit_err!(report, off, "ops/local-reserved-bits-nonzero", "6.10.2"; "local operating point set for obu_xlayer_id {xlayer_id} has ops_reserved_2bits {bits}, which must be 0");
                }
                OpsViolation::ReservedMlayerInfoIdc { ops_id } => {
                    emit_err!(report, off, "ops/mlayer-info-idc-reserved", "6.10.2"; "global operating point set {ops_id} has ops_mlayer_info_idc == 3, which is reserved");
                }
                OpsViolation::PayloadSizeMismatch {
                    ops_id,
                    payload_index,
                    declared,
                    computed,
                } => {
                    emit_err!(report, off, "ops/payload-size-mismatch", "6.10.2"; "ops_data_size declares {declared} byte(s) for OPS {ops_id} payload index {payload_index}, but {computed} byte(s) were parsed");
                }
                OpsViolation::PtlReservedBits {
                    ops_id,
                    payload_index,
                    xlayer_id,
                    bits,
                } => {
                    emit_err!(report, off, "ops/ptl-reserved-bits-nonzero", "6.10.4"; "ops_ptl_reserved_2bits is {bits} for OPS {ops_id} payload index {payload_index} extended layer {xlayer_id}, which must be 0");
                }
                OpsViolation::InheritedOpIndexOutOfRange {
                    ops_id,
                    xlayer_id,
                    ref_ops_id,
                    ref_op_index,
                    ..
                } => {
                    emit_err!(report, off, "ops/inherited-op-index-out-of-range", "6.10.2"; "OPS {ops_id} payload extended layer {xlayer_id} inherits from ops_embedded_ops_id {ref_ops_id} ops_embedded_op_index {ref_op_index}, which is out of range for the referenced operating point set");
                }
            },
        );
    }

    pub(super) fn check_ops_entry(
        dep_emitted: &mut ReportedDependencies,
        off: ByteOffset,
        ops_id: u8,
        entry: &OpsExplicitEntry,
        seq_id: SequenceHeaderId,
        general: &SequenceHeaderGeneral,
        report: &mut ValidationReport,
    ) {
        let seq_tag = pack_seq_tag(entry.xlayer_id, seq_id);
        let ops_key = (u64::from(ops_id) << 32) | u64::from(entry.payload_index);
        let (pi, x, sid) = (entry.payload_index, entry.xlayer_id.get(), seq_id.get());
        if let Some((c, r)) =
            mlayer_closure_violation(entry.info.mlayer_map, general.mlayer_dependency_map)
            && dep_emitted
                .entry(seq_tag)
                .or_default()
                .insert(("dep_ops_m", ops_key, off.get(), 0))
        {
            emit_err!(report, off, "ops/mlayer-dependency-missing", "6.10.7"; "OPS {ops_id} operating point {pi} for extended layer {x} includes embedded layer {c} but not embedded layer {r}, which the activated sequence header {sid}'s MLayerDependencyMap[{c}][{r}] requires");
        }
        for &(m, tlayer_mask) in &entry.info.tlayer_maps {
            if let Some((c, r)) =
                tlayer_closure_violation(m, tlayer_mask, &general.tlayer_dependency_map)
                && dep_emitted.entry(seq_tag).or_default().insert((
                    "dep_ops_t",
                    ops_key,
                    off.get(),
                    u64::from(m),
                ))
            {
                emit_err!(report, off, "ops/tlayer-dependency-missing", "6.10.7"; "OPS {ops_id} operating point {pi} for extended layer {x} includes temporal layer {c} of embedded layer {m} but not temporal layer {r}, which the activated sequence header {sid}'s TLayerDependencyMap[{m}][{c}][{r}] requires");
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct OpsBufferDelayKey {
    pub(super) xlayer: ExtendedLayerId,
    pub(super) ops_id: u8,
    pub(super) op_index: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BufferDelayScope {
    pub(super) cvs_epoch: u64,
    pub(super) reset_generation: u64,
    pub(super) targeted_reset_generation: u64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct BufferDelayBaseline {
    pub(super) sum: u64,
    pub(super) scope: BufferDelayScope,
    pub(super) tu_index: u64,
}

fn ops_buffer_delay_diag(
    intra_cvs: bool,
    key: OpsBufferDelayKey,
    previous_sum: u64,
    sum: u64,
    offset: ByteOffset,
) -> Diagnostic {
    let (severity, rule_id, detail) = if intra_cvs {
        (
            crate::diagnostic::Severity::Error,
            "decoder-model/buffer-delay-sum-changed",
            "within one coded video sequence with no intervening OPS reset; § 6.10.5 requires the sum be kept constant",
        )
    } else {
        (
            crate::diagnostic::Severity::Warning,
            "decoder-model/buffer-delay-sum-changed-across-cvs",
            "across a coded-video-sequence or OPS-reset boundary; the § 6.4.13 / § 6.10.5 \"video sequence\" scope is unspecified, so this finding is advisory under the broad reading",
        )
    };
    Diagnostic::new(
        severity,
        rule_id,
        format!(
            "operating point set {} operating point {} for obu_xlayer_id {} changes its ops_decoder_buffer_delay + ops_encoder_buffer_delay sum from {previous_sum} to {sum} {detail}",
            key.ops_id, key.op_index, key.xlayer.get(),
        ),
    )
    .with_spec_section("6.10.5")
    .with_byte_offset(offset)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct SeqBufferDelayBaseline {
    pub(super) sum: u64,
    pub(super) cvs_epoch: u64,
    pub(super) seq_header_id: SequenceHeaderId,
}

impl ValidatorContext {
    fn check_ops_buffer_delay_sums(
        &mut self,
        obu: &ObuEnvelope<'_>,
        ops: &OperatingPointSet,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if options.has_external_hls() {
            return;
        }
        let scope = BufferDelayScope {
            cvs_epoch: self.cvs.cvs_generation_epoch(ops.xlayer_id),
            reset_generation: self.ops.effective_reset_generation(ops.xlayer_id)
                + u64::from(ops.reset_flag),
            targeted_reset_generation: self
                .ops
                .targeted_reset_generation(ops.xlayer_id, ops.ops_id),
        };
        let (cvs_started, tu_index) = (self.cvs.cvs_started(ops.xlayer_id), self.cvs.tu_index);
        if ops.ops_cnt > 0 && !self.ops_buffer_delay_sums.is_empty() {
            let mut explicit_mask = 0u32;
            for p in &ops.payloads {
                if p.decoder_model_info.is_some() && p.index < 32 {
                    explicit_mask |= 1u32 << p.index;
                }
            }
            self.ops_buffer_delay_sums.retain(|k, _| {
                k.xlayer != ops.xlayer_id
                    || k.ops_id != ops.ops_id
                    || (k.op_index < 32 && (explicit_mask & (1u32 << k.op_index)) != 0)
            });
        }
        for payload in &ops.payloads {
            let Some(info) = &payload.decoder_model_info else {
                continue;
            };
            let sum = u64::from(info.decoder_buffer_delay) + u64::from(info.encoder_buffer_delay);
            let key = OpsBufferDelayKey {
                xlayer: ops.xlayer_id,
                ops_id: ops.ops_id,
                op_index: payload.index,
            };
            if let Some(prev) = self.ops_buffer_delay_sums.get(&key).copied()
                && prev.sum != sum
            {
                if prev.scope == scope {
                    let diag = ops_buffer_delay_diag(true, key, prev.sum, sum, obu.offset);
                    if cvs_started {
                        let on_drop = ops_buffer_delay_diag(false, key, prev.sum, sum, obu.offset);
                        self.cvs.defer_or_emit_with_replacement(
                            ops.xlayer_id,
                            prev.tu_index,
                            diag,
                            Some(on_drop),
                            report,
                        );
                    } else if prev.tu_index == tu_index && !ops.xlayer_id.is_global() {
                        self.cvs.defer_pre_cvs(ops.xlayer_id, diag);
                    }
                } else {
                    report.push(ops_buffer_delay_diag(false, key, prev.sum, sum, obu.offset));
                }
            }
            self.ops_buffer_delay_sums.insert(
                key,
                BufferDelayBaseline {
                    sum,
                    scope,
                    tu_index,
                },
            );
        }
    }

    pub(super) fn check_seq_buffer_delay_sum(
        &mut self,
        xlayer: ExtendedLayerId,
        activating_offset: ByteOffset,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if options.has_external_hls() {
            return;
        }
        let Some((seq_id, general)) = self.agreement_activation_for(xlayer) else {
            return;
        };
        let x_idx = usize::from(xlayer.get());
        let Some(info) = general.decoder_model_info else {
            self.seq_buffer_delay_sums[x_idx] = None;
            return;
        };
        let sum = u64::from(info.decoder_buffer_delay) + u64::from(info.encoder_buffer_delay);
        let cvs_epoch = self.cvs.cvs_generation_epoch(xlayer);
        if let Some(prev) = self.seq_buffer_delay_sums[x_idx]
            && prev.cvs_epoch != cvs_epoch
            && prev.sum != sum
        {
            emit_warn!(report, activating_offset, "decoder-model/buffer-delay-sum-changed-across-cvs", "6.4.13"; "the activated sequence header for extended layer {} changes its decoder_buffer_delay + encoder_buffer_delay sum from {} (sequence header {}) to {sum} (sequence header {}) across a coded-video-sequence boundary; the § 6.4.13 \"video sequence\" scope is unspecified, so this finding is advisory under the broad reading", xlayer.get(), prev.sum, prev.seq_header_id.get(), seq_id.get());
        }
        self.seq_buffer_delay_sums[x_idx] = Some(SeqBufferDelayBaseline {
            sum,
            cvs_epoch,
            seq_header_id: seq_id,
        });
    }

    pub(super) fn observe_buffer_removal_timing(
        &mut self,
        obu: &ObuEnvelope<'_>,
        brt: &splot_core::headers::buffer_removal_timing::BufferRemovalTiming,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let Some((br_ops_id, br_ops_cnt)) = brt.ops_reference() else {
            return;
        };
        let xlayer = obu.header.extended_layer_id;
        if let Some(rec) = self.ops.get(xlayer, br_ops_id) {
            let (rec_cnt, rec_off) = (rec.ops_cnt, rec.offset);
            self.note_rap_reference(
                RapHlsKey::OperatingPointSet {
                    xlayer: xlayer.get(),
                    ops_id: br_ops_id,
                },
                xlayer,
                obu.offset,
            );
            if br_ops_cnt != rec_cnt {
                let def = rec_off.map_or_else(
                    || "supplied externally".to_owned(),
                    |o| format!("defined at byte {o}"),
                );
                emit_err!(report, obu.offset, "brt/ops-count-mismatch", "6.11"; "OBU_BUFFER_REMOVAL_TIMING references ops_id {br_ops_id} for obu_xlayer_id {} with br_ops_cnt {br_ops_cnt}, but the active operating point set ({def}) has ops_cnt {rec_cnt}", xlayer.get());
            }
        } else if !matches!(&options.external_hls, ExternalHlsMode::Provided(s) if s.has_operating_point_set(xlayer.get(), br_ops_id))
        {
            emit_err!(report, obu.offset, "brt/unavailable-operating-point-set", "7.3.8.5"; "OBU_BUFFER_REMOVAL_TIMING references ops_id {br_ops_id} for obu_xlayer_id {}, but no operating point set with that id is available in-band or declared as external HLS", xlayer.get());
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct MsdoSubstreamMax {
    pub(super) ceilings: [Option<SubStreamCeiling>; 32],
    pub(super) doh_constraint_flag: bool,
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

#[derive(Debug, Default)]
pub(super) struct MsdoIdentityTracker {
    pub(super) previous: Option<u64>,
    pub(super) current_tu: Vec<(u64, ByteOffset)>,
    pub(super) current_tu_is_rap: bool,
}

impl MsdoIdentityTracker {
    pub(super) fn note_msdo(&mut self, fingerprint: u64, offset: ByteOffset) {
        self.current_tu.push((fingerprint, offset));
    }
    pub(super) fn note_random_access_point(&mut self) {
        self.current_tu_is_rap = true;
    }
    pub(super) fn complete_temporal_unit(&mut self, report: &mut ValidationReport) {
        let is_rap = self.current_tu_is_rap;
        for (fp, off) in std::mem::take(&mut self.current_tu) {
            if !is_rap && self.previous.is_some_and(|prev| prev != fp) {
                emit_err!(report, off, "msdo/non-rap-not-identical", "7.3.8.2"; "an OBU_MSDO in a temporal unit that is not a random access point (it contains no CLK / OLK / RAS OBU, § 7.4.1) differs from the previous OBU_MSDO; § 7.3.8.2 requires a non-random-access-point OBU_MSDO to be identical to the previous OBU_MSDO");
            }
            self.previous = Some(fp);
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
        let obs = self.msdo.observe(&msdo);
        self.cmvs.note_msdo(obs);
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
            .any(|s| s.offset == obu.offset)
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

    pub(super) fn check_substream_max_ceilings(
        &mut self,
        xlayer: ExtendedLayerId,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options) {
            return;
        }
        let Some(sub_max) = self.msdo_substream_max.as_ref() else {
            return;
        };
        let Some(ceiling) = sub_max.ceilings[usize::from(xlayer.get())] else {
            return;
        };
        let msdo_off = sub_max.offset;
        let Some((seq_id, general)) = self.frame_confirmed_activation_for(xlayer) else {
            return;
        };
        let anchor = self
            .hls
            .sequence(xlayer, seq_id)
            .and_then(|s| s.offset)
            .unwrap_or(msdo_off);
        let key = (
            "msdo_sub",
            u64::from_le_bytes([
                xlayer.get(),
                seq_id.get(),
                ceiling.max_profile,
                ceiling.max_level,
                ceiling.max_tier,
                0,
                0,
                0,
            ]),
            self.cvs.cvs_generation_epoch(xlayer),
            annex_a_value_space_fingerprint(&general),
            0,
        );
        if !self.emitted_once.insert(key) {
            return;
        }
        for (rule, val, max, sf, mf) in [
            (
                "msdo/substream-profile-exceeds-max",
                general.seq_profile_idc.get(),
                ceiling.max_profile,
                "seq_profile_idc",
                "sub_stream_max_profile",
            ),
            (
                "msdo/substream-level-exceeds-max",
                general.seq_level_idx.get(),
                ceiling.max_level,
                "seq_level_idx",
                "sub_stream_max_level",
            ),
            (
                "msdo/substream-tier-exceeds-max",
                u8::from(matches!(general.seq_tier, Tier::High)),
                ceiling.max_tier,
                "seq_tier",
                "sub_stream_max_tier",
            ),
        ] {
            if val > max {
                emit_err!(report, anchor, rule, "6.6"; "the sequence header activated for sub-stream obu_xlayer_id {} has {sf} {val}, exceeding the MSDO's {mf} {max} for that sub-stream (§ 6.6)", xlayer.get());
            }
        }
    }

    fn check_doh_constraint_required(
        &mut self,
        xlayer: ExtendedLayerId,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options) {
            return;
        }
        let Some(sub_max) = self
            .msdo_substream_max
            .as_ref()
            .filter(|m| !m.doh_constraint_flag)
        else {
            return;
        };
        let msdo_offset = sub_max.offset;
        let Some((seq_id, general)) = self.frame_confirmed_activation_for(xlayer) else {
            return;
        };
        if general.monotonic_output_order_flag {
            return;
        }
        if self.emitted_once.insert((
            "msdo_doh",
            pack_seq_tag(xlayer, seq_id),
            self.cvs.cvs_generation_epoch(xlayer),
            0,
            0,
        )) {
            emit_err!(report, msdo_offset, "msdo/doh-constraint-required", "6.6"; "the sequence header activated for extended layer {} has monotonic_output_order_flag == 0 inside a coded multistream video sequence, but the MSDO's multistream_doh_constraint_flag == 0; § 6.6 requires multistream_doh_constraint_flag == 1 when any activated sequence header has monotonic_output_order_flag == 0", xlayer.get());
        }
    }
}

pub(super) use splot_core::hls_state::cmvs::{CmvsState, MonotonicVerdict};

pub(super) type CmvsTracker = splot_core::hls_state::cmvs::CmvsTracker<Diagnostic>;

impl ValidatorContext {
    pub(super) fn doh_constraint_flag_active_for_completed_tu(&self, before: Option<u64>) -> bool {
        let window = self.cmvs.current_cmvs_start_tu_index().or(before);
        let msdo_flag = self
            .msdo_substream_max
            .as_ref()
            .is_some_and(|m| m.doh_constraint_flag);
        let lcr_flag = window.is_some_and(|start| {
            self.activated_global_lcr_where(|_, r| r.observed_tu_index >= start)
                .is_some_and(|(_, r)| r.info.doh_constraint_flag)
        });
        msdo_flag || lcr_flag
    }

    pub(super) fn resolve_deferred_doh_constraint(
        &mut self,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if self.cmvs.committed_inside() {
            for xlayer in self.frame_confirmed_xlayers_in_current_cmvs().iter() {
                self.check_doh_constraint_required(xlayer, options, report);
            }
        }
    }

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
            .retain(|s| s.observed_tu_index >= cmvs_start);
        let Some((global_id, global)) =
            self.activated_global_lcr_where(|_, r| r.observed_tu_index >= cmvs_start)
        else {
            return;
        };
        let global = global.clone();
        for snap in &self.msdo_agreement_snapshots {
            Self::check_lcr_msdo_agreement(
                &mut self.emitted_once,
                global_id,
                &global,
                &snap.msdo,
                snap.offset,
                report,
            );
        }
        self.check_lcr_doh_constraint_required(global_id, &global, report);
    }

    pub(super) fn resolve_deferred_cmvs_boundary(
        &mut self,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if external_declares_sequence_header(options)
            || !self.cmvs.last_completed_is_boundary_divergence_candidate()
        {
            return;
        }
        let (Some(sub_max), Some(boundary_tu)) = (
            self.msdo_substream_max.as_ref(),
            self.cmvs.last_completed_tu_index(),
        ) else {
            return;
        };
        let msdo_off = sub_max.offset;
        let Some((global_id, global)) = self.activated_global_lcr_where(|x, _| {
            self.frame_confirmed_activation_tu[usize::from(x.get())] == Some(boundary_tu)
        }) else {
            return;
        };
        let global_off = global.offset;
        if self
            .emitted_once
            .insert(("cmvs_boundary", msdo_off.get(), 0, 0, 0))
        {
            emit_err!(report, global_off, "cmvs/boundary-set-mismatch", "7.3.2"; "§ 7.3.2: a temporal unit begins a new coded video sequence with no OBU_MSDO but with the activated global layer configuration record {global_id}, so it ends the coded multistream video sequence under the MSDO-alone boundary rules yet continues it under the MSDO-plus-global-LCR rules; § 7.3.2 requires the two boundary sets to be identical in a CMVS containing both an OBU_MSDO and an activated global LCR");
        }
    }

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
            let Ok(x_u8) = u8::try_from(idx) else {
                continue;
            };
            let other = ExtendedLayerId::from_bits(x_u8);
            if active.is_none() || other == xlayer {
                continue;
            }
            if let Some((_, og)) = self.agreement_activation_for(other)
                && og.monotonic_output_order_flag != flag
            {
                disagreements.push(diag_err!(byte_offset, "sequence-state/monotonic-output-order-mismatch", "6.4.1"; "obu_xlayer_id {} activates a sequence header with monotonic_output_order_flag {} but obu_xlayer_id {} is associated with monotonic_output_order_flag {} in the same coded multistream video sequence; all extended layers must agree", xlayer.get(), u8::from(flag), other.get(), u8::from(og.monotonic_output_order_flag)));
            }
        }
        for d in disagreements {
            match verdict {
                MonotonicVerdict::EmitNow => report.push(d),
                MonotonicVerdict::Defer => self.cmvs.queue_provisional_monotonic(d),
                MonotonicVerdict::Skip => {}
            }
        }
    }
}
