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
    pub(super) maps: Option<LcrEmbeddedMaps>,
    pub(super) ptl: Option<LcrPtlSnapshot>,
    pub(super) rep_info: Option<LcrRepInfoSnapshot>,
}

#[derive(Debug, Clone)]
pub(super) struct LcrAssociation {
    pub(super) lcr_is_global: bool,
    pub(super) lcr_id: u8,
    pub(super) global_reference: Option<u8>,
    pub(super) global_record: Option<GlobalLcrRecord>,
    pub(super) details: LcrLayerDetails,
}

#[derive(Debug, Clone)]
pub(super) struct LcrEmbeddedMaps {
    pub(super) mlayer_map: u8,
    pub(super) tlayer_maps: Vec<(u8, u8)>,
    pub(super) max_expected: Vec<(u8, Option<u32>, Option<u32>)>,
    pub(super) offset: ByteOffset,
}

impl LcrEmbeddedMaps {
    fn from_info(
        embedded: &splot_core::headers::layer_config_record::LcrEmbeddedLayerInfo,
        offset: ByteOffset,
    ) -> Self {
        Self {
            mlayer_map: embedded.mlayer_map,
            tlayer_maps: embedded
                .layers
                .iter()
                .map(|l| (l.mlayer_index, l.tlayer_map))
                .collect(),
            max_expected: embedded
                .layers
                .iter()
                .map(|l| (l.mlayer_index, l.max_expected_width, l.max_expected_height))
                .collect(),
            offset,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LcrPtlSnapshot {
    pub(super) seq_profile_idc: u8,
    pub(super) max_level_idx: u8,
    pub(super) tier_flag: u8,
    pub(super) max_mlayer_count: u8,
    pub(super) offset: ByteOffset,
}

impl LcrPtlSnapshot {
    fn from_info(
        ptl: splot_core::headers::layer_config_record::LcrSeqProfileTierLevelInfo,
        offset: ByteOffset,
    ) -> Self {
        Self {
            seq_profile_idc: ptl.seq_profile_idc.get(),
            max_level_idx: ptl.max_level_idx,
            tier_flag: u8::from(ptl.tier_flag),
            max_mlayer_count: ptl.max_mlayer_count,
            offset,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LcrRepInfoSnapshot {
    pub(super) max_pic_width: u32,
    pub(super) max_pic_height: u32,
    pub(super) format: Option<LcrFormatInfo>,
    pub(super) cropping: Option<CroppingWindow>,
    pub(super) offset: ByteOffset,
}

impl LcrRepInfoSnapshot {
    fn from_info(rep_info: &LcrRepInfo, offset: ByteOffset) -> Self {
        Self {
            max_pic_width: rep_info.max_pic_width,
            max_pic_height: rep_info.max_pic_height,
            format: rep_info.format_info,
            cropping: rep_info.cropping_window,
            offset,
        }
    }
}

pub(super) use splot_core::hls_state::ops::{mlayer_closure_violation, tlayer_closure_violation};

fn pack_lcr_key(
    xlayer: ExtendedLayerId,
    seq_id: SequenceHeaderId,
    is_global: bool,
    lcr_id: u8,
    tag: u8,
) -> u64 {
    u64::from_le_bytes([
        xlayer.get(),
        seq_id.get(),
        u8::from(is_global),
        lcr_id,
        tag,
        0,
        0,
        0,
    ])
}

fn pack_seq_tag(xlayer: ExtendedLayerId, seq_id: SequenceHeaderId) -> u64 {
    u64::from(xlayer.get()) | (u64::from(seq_id.get()) << 8)
}

impl ValidatorContext {
    pub(super) fn observe_layer_config_record(
        &mut self,
        obu: &ObuEnvelope<'_>,
        record: &LayerConfigurationRecord,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        let xlayer = obu.header.extended_layer_id;
        let lcr_availability_decidable =
            !matches!(options.external_hls, ExternalHlsMode::Provided(_));
        match record {
            LayerConfigurationRecord::Global(info) => {
                self.cmvs.note_global_lcr_present();
                self.annex_a_iop.note_global_lcr(obu.offset);
                self.hls
                    .record_global_lcr(info.global_config_record_id, info.xlayer_map);
                self.rap_replay.note_resend(
                    RapHlsKey::LayerConfigurationRecord {
                        xlayer: GLOBAL_XLAYER_ID.get(),
                        id: info.global_config_record_id,
                    },
                    obu.header.extended_layer_id,
                );
                if let Some(slot) = self
                    .global_lcr_records
                    .get_mut(usize::from(info.global_config_record_id))
                {
                    *slot = Some(GlobalLcrRecord {
                        info: std::sync::Arc::new(info.clone()),
                        offset: obu.offset,
                        observed_tu_index: self.cvs.tu_index,
                    });
                }
                self.hls
                    .clear_global_lcr_details(info.global_config_record_id);
                for ptl in &info.seq_ptl_infos {
                    let key = (
                        info.global_config_record_id,
                        ExtendedLayerId::from_bits(ptl.xlayer_id),
                    );
                    self.hls.global_lcr_details.entry(key).or_default().ptl =
                        Some(LcrPtlSnapshot::from_info(*ptl, obu.offset));
                }
                for payload in &info.payloads {
                    let key = (
                        info.global_config_record_id,
                        ExtendedLayerId::from_bits(payload.xlayer_id),
                    );
                    let entry = self.hls.global_lcr_details.entry(key).or_default();
                    if let Some(embedded) = &payload.xlayer_info.embedded_layer_info {
                        entry.maps = Some(LcrEmbeddedMaps::from_info(embedded, obu.offset));
                    }
                    if let Some(rep_info) = &payload.xlayer_info.rep_info {
                        entry.rep_info = Some(LcrRepInfoSnapshot::from_info(rep_info, obu.offset));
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
                            obu.offset,
                        );
                    } else if lcr_availability_decidable {
                        report.err(
                            "lcr/global-lcr-unavailable",
                            "7.3.8.3",
                            obu.offset,
                            format!(
                                "local layer configuration record for obu_xlayer_id {} \
                                     references lcr_global_id {}, but no global layer \
                                     configuration record with that id is available in-band \
                                     (external HLS is disabled)",
                                xlayer.get(),
                                info.global_id
                            ),
                        );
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
                            obu.offset,
                        );
                    } else if lcr_availability_decidable {
                        report.err(
                            "atlas/local-atlas-unavailable",
                            "7.3.8.4",
                            obu.offset,
                            format!(
                                "local layer configuration record for obu_xlayer_id {} \
                                     references lcr_local_atlas_id {}, but no local atlas segment \
                                     OBU with that id is available in-band for that extended layer \
                                     (external HLS is disabled)",
                                xlayer.get(),
                                atlas_id
                            ),
                        );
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
                        .as_ref()
                        .map(|e| LcrEmbeddedMaps::from_info(e, obu.offset)),
                    ptl: info
                        .seq_ptl_info
                        .map(|p| LcrPtlSnapshot::from_info(p, obu.offset)),
                    rep_info: info
                        .xlayer_info
                        .rep_info
                        .as_ref()
                        .map(|r| LcrRepInfoSnapshot::from_info(r, obu.offset)),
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
        if seq_lcr_id == 0 {
            return;
        }
        let xlayer = obu.header.extended_layer_id;

        if self.hls.has_local_lcr(xlayer, seq_lcr_id) {
            return;
        }
        if let Some(xlayer_map) = self.hls.global_lcr_xlayer_map(seq_lcr_id) {
            let xlayer_bit = xlayer.get();
            if !matches!(options.external_hls, ExternalHlsMode::Provided(_))
                && xlayer_bit < 31
                && xlayer_map & (1u32 << xlayer_bit) == 0
            {
                report.err(
                    "lcr/global-xlayer-map-missing-xlayer",
                    "6.4.1",
                    obu.offset,
                    format!(
                        "sequence header for obu_xlayer_id {} references global layer \
                             configuration record {seq_lcr_id} via seq_lcr_id, but that xlayer is \
                             not set in its lcr_xlayer_map (0x{xlayer_map:08x})",
                        xlayer.get()
                    ),
                );
            }
            return;
        }

        if !matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            report.err("hls/unavailable-layer-configuration-record", "7.3.8.3", obu.offset, format!(
                        "sequence header references seq_lcr_id {seq_lcr_id}, but no local layer \
                         configuration record in obu_xlayer_id {} and no global layer configuration \
                         record with that id is available in-band (external HLS is disabled)",
                        xlayer.get()
                    ));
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
    pub(super) fn activated_global_lcr(&self) -> Option<(u8, &GlobalLcrRecord)> {
        let cmvs_start = self.cmvs.current_cmvs_start_tu_index()?;
        self.activated_global_lcr_in_window(cmvs_start)
    }

    pub(super) fn activated_global_lcr_in_window(
        &self,
        cmvs_start: u64,
    ) -> Option<(u8, &GlobalLcrRecord)> {
        self.activated_global_lcr_where(|_xlayer, record| record.observed_tu_index >= cmvs_start)
    }

    pub(super) fn activated_global_lcr_in_tu(
        &self,
        boundary_tu_index: u64,
    ) -> Option<(u8, &GlobalLcrRecord)> {
        self.activated_global_lcr_where(|xlayer, _record| {
            self.frame_confirmed_activation_tu[usize::from(xlayer.get())]
                .is_some_and(|tu| tu == boundary_tu_index)
        })
    }

    pub(super) fn activated_global_lcr_where(
        &self,
        accept: impl Fn(ExtendedLayerId, &GlobalLcrRecord) -> bool,
    ) -> Option<(u8, &GlobalLcrRecord)> {
        for xlayer in self.frame_confirmed_xlayers.iter() {
            let Some((seq_header_id, _)) = self.agreement_activation_for(xlayer) else {
                continue;
            };
            let Some(association) = self.lcr_associations.get(&(xlayer, seq_header_id)) else {
                continue;
            };
            if !association.lcr_is_global {
                continue;
            }
            let Some(record) = association.global_record.as_ref() else {
                continue;
            };
            if accept(xlayer, record) {
                return Some((association.lcr_id, record));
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
        let association = self.lcr_associations.get(&(xlayer, sequence));
        self.active_global_lcr_references[usize::from(xlayer.get())] =
            Some(ActiveGlobalLcrReference {
                activation_tu: self.cvs.tu_index,
                id: association.and_then(|association| association.global_reference),
                direct_offset: association
                    .and_then(|association| association.global_record.as_ref())
                    .map(|record| record.offset),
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
        if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            return;
        }

        let activates_global = key_layers != 0
            && self
                .active_global_lcr_references
                .iter()
                .flatten()
                .any(|active| {
                    active.activation_tu == completed_tu && active.direct_offset.is_some()
                });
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
            .filter_map(|(active, xlayer)| {
                let active = active.as_ref()?;
                (active.activation_tu >= start
                    && declared.is_none_or(|msdo| msdo.ceilings[usize::from(xlayer)].is_some()))
                .then_some((xlayer, active))
            });
        let Some((expected, offset)) = active_in_group
            .clone()
            .find_map(|(_, active)| active.id.zip(active.direct_offset))
        else {
            return;
        };
        let mut mismatches = 0;
        for (xlayer, active) in active_in_group {
            let global_reference = active.id;
            if global_reference == Some(expected) {
                continue;
            }
            let bit = 1 << xlayer;
            mismatches |= bit;
            if self.global_lcr_group_mismatches & bit != 0 {
                continue;
            }
            let observed = global_reference.map_or_else(|| "none".to_owned(), |id| id.to_string());
            report.err("lcr/global-reference-mismatch", "6.8.2", offset, format!(
                        "Extended layer {xlayer} references global LCR {observed}. Expected global LCR {expected}."
                    ));
        }
        self.global_lcr_group_mismatches = mismatches;
    }

    pub(super) fn check_lcr_msdo_agreement(
        &mut self,
        global_id: u8,
        global: &GlobalLcrRecord,
        msdo: &MultistreamDecoderOperation,
        msdo_offset: ByteOffset,
        report: &mut ValidationReport,
    ) {
        let mut violations = Vec::new();
        check_msdo_global_lcr_agreement(msdo, &global.info, |v| violations.push(v));
        for violation in violations {
            let (rule_id, field, message) = match violation {
                MsdoLcrViolation::StreamCountMismatch {
                    msdo_count,
                    lcr_count,
                } => (
                    "lcr/msdo-stream-count-mismatch",
                    0,
                    format!(
                        "§ 6.8.2: the OBU_MSDO declares num_streams_minus_2 + 2 = {msdo_count} \
                         but the activated global layer configuration record {global_id} has \
                         LcrMaxNumXLayerCount = {lcr_count} (the set-bit count of \
                         lcr_xlayer_map); they must be equal"
                    ),
                ),
                MsdoLcrViolation::SubXLayerNotInLcr { sub_xlayer_id } => (
                    "lcr/msdo-sub-xlayer-not-in-lcr",
                    u32::from(sub_xlayer_id),
                    format!(
                        "§ 6.8.2: the OBU_MSDO names sub_xlayer_id {sub_xlayer_id} but it is not \
                         a set bit of the activated global layer configuration record \
                         {global_id}'s lcr_xlayer_map (LcrXLayerID[]); every sub_xlayer_id must \
                         be in LcrXLayerID[]"
                    ),
                ),
                MsdoLcrViolation::DohFlagMismatch {
                    msdo: msdo_doh,
                    lcr: lcr_doh,
                } => (
                    "lcr/msdo-doh-flag-mismatch",
                    0,
                    format!(
                        "§ 6.8.2: multistream_doh_constraint_flag ({}) differs from the activated \
                         global layer configuration record {global_id}'s lcr_doh_constraint_flag \
                         ({}); they must be equal",
                        u8::from(msdo_doh),
                        u8::from(lcr_doh),
                    ),
                ),
                MsdoLcrViolation::AggregateConfigProfileMismatch {
                    profile_idc,
                    config_idc,
                } => (
                    "lcr/msdo-aggregate-mismatch",
                    100,
                    format!(
                        "§ 6.8.2: multistream_profile_idc ({profile_idc}) is not consistent with \
                         the activated global layer configuration record {global_id}'s \
                         lcr_config_idc ({config_idc}) per Annex A.3 Table A.6"
                    ),
                ),
                MsdoLcrViolation::AggregateInteropMismatch { iop, max_interop } => (
                    "lcr/msdo-aggregate-mismatch",
                    101,
                    format!(
                        "§ 6.8.2: the interoperability point ({iop}) of multistream_profile_idc \
                         ({}) per Annex A.2 Table A.1 differs from the activated global layer \
                         configuration record {global_id}'s lcr_max_interop ({max_interop})",
                        msdo.multistream_profile_idc.get(),
                    ),
                ),
                MsdoLcrViolation::AggregateLevelMismatch {
                    msdo: msdo_level,
                    lcr: lcr_level,
                } => (
                    "lcr/msdo-aggregate-mismatch",
                    102,
                    format!(
                        "§ 6.8.2: multistream_level_idx ({msdo_level}) differs from the activated \
                         global layer configuration record {global_id}'s lcr_aggregate_level_idx \
                         ({lcr_level})"
                    ),
                ),
                MsdoLcrViolation::AggregateTierMismatch {
                    msdo: msdo_tier,
                    lcr: lcr_tier,
                } => (
                    "lcr/msdo-aggregate-mismatch",
                    103,
                    format!(
                        "§ 6.8.2: multistream_tier ({msdo_tier}) differs from the activated \
                         global layer configuration record {global_id}'s lcr_max_tier_flag ({})",
                        u8::from(lcr_tier),
                    ),
                ),
                MsdoLcrViolation::SubStreamPtlMissing { .. } => continue,
                MsdoLcrViolation::SubStreamPtlMismatch { sub_xlayer_id, .. } => {
                    let Some(sub) = msdo
                        .sub_streams()
                        .iter()
                        .find(|s| s.sub_xlayer_id == sub_xlayer_id)
                    else {
                        continue;
                    };
                    let Some(ptl) = global
                        .info
                        .seq_ptl_infos
                        .iter()
                        .find(|p| p.xlayer_id == sub_xlayer_id)
                    else {
                        continue;
                    };
                    (
                        "lcr/msdo-substream-ptl-mismatch",
                        u32::from(sub_xlayer_id),
                        format!(
                            "§ 6.8.2: for sub_xlayer_id {sub_xlayer_id}, the OBU_MSDO's \
                             (sub_stream_max_profile, sub_stream_max_level, sub_stream_max_tier) \
                             = ({}, {}, {}) must equal the activated global layer configuration \
                             record {global_id}'s (lcr_seq_profile_idc, lcr_max_level_idx, \
                             lcr_tier_flag) = ({}, {}, {})",
                            sub.sub_stream_max_profile,
                            sub.sub_stream_max_level,
                            sub.sub_stream_max_tier,
                            ptl.seq_profile_idc.get(),
                            ptl.max_level_idx,
                            u8::from(ptl.tier_flag),
                        ),
                    )
                }
            };
            self.push_lcr_agreement(
                rule_id,
                global_id,
                msdo_offset,
                global.offset,
                msdo_offset,
                field,
                message,
                report,
            );
        }
    }

    pub(super) fn check_lcr_doh_constraint_required(
        &mut self,
        global_id: u8,
        global: &GlobalLcrRecord,
        report: &mut ValidationReport,
    ) {
        if global.info.doh_constraint_flag {
            return;
        }
        let xlayers = self.frame_confirmed_xlayers_in_current_cmvs();
        for xlayer in xlayers.iter() {
            let Some((seq_header_id, general)) = self.active_general_for(xlayer) else {
                continue;
            };
            if general.monotonic_output_order_flag {
                continue;
            }
            let anchor = self
                .hls
                .sequence(xlayer, seq_header_id)
                .and_then(|stored| stored.offset)
                .unwrap_or(global.offset);
            self.push_lcr_agreement(
                "lcr/doh-constraint-required",
                global_id,
                anchor,
                global.offset,
                anchor,
                u32::from(xlayer.get()),
                format!(
                    "§ 6.8.2: the sequence header activated for extended layer {} has \
                     monotonic_output_order_flag == 0 inside a coded multistream video sequence, \
                     but the activated global layer configuration record {global_id}'s \
                     lcr_doh_constraint_flag == 0; § 6.8.2 requires lcr_doh_constraint_flag == 1 \
                     when any activated sequence header has monotonic_output_order_flag == 0",
                    xlayer.get(),
                ),
                report,
            );
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn push_lcr_agreement(
        &mut self,
        rule_id: &'static str,
        global_id: u8,
        key_a: ByteOffset,
        global_offset: ByteOffset,
        anchor: ByteOffset,
        field: u32,
        message: String,
        report: &mut ValidationReport,
    ) {
        if !self.emitted_once.insert((
            rule_id,
            u64::from(global_id) | (u64::from(field) << 8),
            key_a.get(),
            global_offset.get(),
            0,
        )) {
            return;
        }
        report.err(rule_id, "6.8.2", anchor, message);
    }

    pub(super) fn snapshot_lcr_association(
        &mut self,
        xlayer: ExtendedLayerId,
        seq_header_id: SequenceHeaderId,
        seq_lcr_id: u8,
    ) {
        let key = (xlayer, seq_header_id);
        if seq_lcr_id == 0 {
            self.lcr_associations.remove(&key);
            return;
        }
        let association = if self.hls.has_local_lcr(xlayer, seq_lcr_id) {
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
        match association {
            Some(association) => {
                self.lcr_associations.insert(key, association);
            }
            None => {
                self.lcr_associations.remove(&key);
            }
        }
    }
}

impl ValidatorContext {
    pub(super) fn check_lcr_dependency_agreement(
        &mut self,
        xlayer: ExtendedLayerId,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            return;
        }
        let Some((seq_header_id, general)) = self.frame_confirmed_activation_for(xlayer) else {
            return;
        };
        let Some(association) = self.lcr_associations.get(&(xlayer, seq_header_id)) else {
            return;
        };
        let (lcr_is_global, seq_lcr_id) = (association.lcr_is_global, association.lcr_id);
        let Some(maps) = association.details.maps.as_ref() else {
            return;
        };
        let scope = if lcr_is_global { "global" } else { "local" };
        let seq_tag = pack_seq_tag(xlayer, seq_header_id);
        let base_key = pack_lcr_key(xlayer, seq_header_id, lcr_is_global, seq_lcr_id, 0);

        if let Some((curr, reference)) =
            mlayer_closure_violation(maps.mlayer_map, general.mlayer_dependency_map)
            && self
                .emitted_once
                .insert(("dep_lcr_m", base_key, maps.offset.get(), 0, seq_tag))
        {
            report.err(
                "lcr/mlayer-dependency-missing",
                "6.8.9",
                maps.offset,
                format!(
                    "activated {scope} layer configuration record {seq_lcr_id} includes \
                     embedded layer {curr} but not embedded layer {reference} for \
                     extended layer {}, which the activated sequence header {}'s \
                     MLayerDependencyMap[{curr}][{reference}] requires",
                    xlayer.get(),
                    seq_header_id.get(),
                ),
            );
        }

        for &(mlayer, tlayer_mask) in &maps.tlayer_maps {
            if let Some((curr, reference)) =
                tlayer_closure_violation(mlayer, tlayer_mask, &general.tlayer_dependency_map)
                && self.emitted_once.insert((
                    "dep_lcr_t",
                    base_key,
                    maps.offset.get(),
                    u64::from(mlayer),
                    seq_tag,
                ))
            {
                report.err(
                    "lcr/tlayer-dependency-missing",
                    "6.8.9",
                    maps.offset,
                    format!(
                        "activated {scope} layer configuration record {seq_lcr_id} includes \
                         temporal layer {curr} of embedded layer {mlayer} but not temporal \
                         layer {reference} for extended layer {}, which the activated \
                         sequence header {}'s \
                         TLayerDependencyMap[{mlayer}][{curr}][{reference}] requires",
                        xlayer.get(),
                        seq_header_id.get(),
                    ),
                );
            }
        }
    }

    pub(super) fn check_lcr_ptl_ceilings(
        &mut self,
        xlayer: ExtendedLayerId,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            return;
        }
        let Some((seq_header_id, general)) = self.frame_confirmed_activation_for(xlayer) else {
            return;
        };
        let Some(association) = self.lcr_associations.get(&(xlayer, seq_header_id)) else {
            return;
        };
        let Some(ptl) = association.details.ptl else {
            return;
        };
        let (lcr_is_global, lcr_id, lcr_offset) =
            (association.lcr_is_global, association.lcr_id, ptl.offset);
        let scope = if lcr_is_global { "global" } else { "local" };

        let checks = [
            (
                0u8,
                "lcr/ptl-profile-exceeds-max",
                u32::from(general.seq_profile_idc.get()),
                u32::from(ptl.seq_profile_idc),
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
                u32::from(u8::from(matches!(general.seq_tier, Tier::High))),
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

        for (field, rule_id, header_value, lcr_max, header_name, lcr_name) in checks {
            if header_value > lcr_max
                && self.emitted_once.insert((
                    rule_id,
                    pack_lcr_key(xlayer, seq_header_id, lcr_is_global, lcr_id, field),
                    lcr_offset.get(),
                    u64::from(lcr_max),
                    u64::from(header_value),
                ))
            {
                report.err(
                    rule_id,
                    "6.8.5",
                    lcr_offset,
                    format!(
                        "sequence header {} activated for extended layer {} has {header_name} \
                         {header_value}, exceeding the activated {scope} layer configuration \
                         record {lcr_id}'s {lcr_name}[{}] = {lcr_max} (§ 6.8.5)",
                        seq_header_id.get(),
                        xlayer.get(),
                        xlayer.get(),
                    ),
                );
            }
        }
    }

    pub(super) fn check_lcr_rep_info_agreement(
        &mut self,
        xlayer: ExtendedLayerId,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            return;
        }
        let Some((seq_header_id, general)) = self.frame_confirmed_activation_for(xlayer) else {
            return;
        };
        let Some(association) = self.lcr_associations.get(&(xlayer, seq_header_id)) else {
            return;
        };
        let Some(rep) = association.details.rep_info else {
            return;
        };
        let (lcr_is_global, lcr_id, lcr_offset) =
            (association.lcr_is_global, association.lcr_id, rep.offset);
        let scope = if lcr_is_global { "global" } else { "local" };

        let mut emit = |field: u8, lcr_val: u32, hdr_val: u32, fragment: String| {
            if lcr_val != hdr_val
                && self.emitted_once.insert((
                    "lcr/rep-info-mismatch",
                    pack_lcr_key(xlayer, seq_header_id, lcr_is_global, lcr_id, field),
                    lcr_offset.get(),
                    u64::from(lcr_val),
                    u64::from(hdr_val),
                ))
            {
                report.err(
                    "lcr/rep-info-mismatch",
                    "6.8.8",
                    lcr_offset,
                    format!(
                        "activated {scope} layer configuration record {lcr_id}'s rep info for \
                         extended layer {} disagrees with sequence header {} activated for that \
                         layer: {fragment} (§ 6.8.8)",
                        xlayer.get(),
                        seq_header_id.get(),
                    ),
                );
            }
        };

        let (hw, hh) = (
            general.max_frame_width.get(),
            general.max_frame_height.get(),
        );
        emit(
            0,
            rep.max_pic_width,
            hw,
            format!(
                "lcr_max_pic_width {} != max_frame_width_minus_1 + 1 = {hw}",
                rep.max_pic_width
            ),
        );
        emit(
            1,
            rep.max_pic_height,
            hh,
            format!(
                "lcr_max_pic_height {} != max_frame_height_minus_1 + 1 = {hh}",
                rep.max_pic_height
            ),
        );
        if let Some(fmt) = rep.format {
            let (bd, cf) = (
                u32::from(general.bit_depth_idc.get()),
                u32::from(general.chroma_format_idc.get()),
            );
            emit(
                2,
                fmt.bit_depth_idc,
                bd,
                format!(
                    "lcr_bit_depth_idc {} != bit_depth_idc {bd}",
                    fmt.bit_depth_idc
                ),
            );
            emit(
                3,
                fmt.chroma_format_idc,
                cf,
                format!(
                    "lcr_chroma_format_idc {} != chroma_format_idc {cf}",
                    fmt.chroma_format_idc
                ),
            );
        }
        let (lcr_cp, hdr_cp) = (
            u32::from(rep.cropping.is_some()),
            u32::from(general.seq_cropping_window_present_flag),
        );
        emit(
            4,
            lcr_cp,
            hdr_cp,
            format!(
                "lcr_cropping_window_present_flag {lcr_cp} != seq_cropping_window_present_flag {hdr_cp}"
            ),
        );
        if let Some(lcr) = rep.cropping {
            let crop = general.cropping_window;
            for (field, lv, hv, name) in [
                (5, lcr.left, crop.left, "left"),
                (6, lcr.right, crop.right, "right"),
                (7, lcr.top, crop.top, "top"),
                (8, lcr.bottom, crop.bottom, "bottom"),
            ] {
                emit(
                    field,
                    lv,
                    hv,
                    format!(
                        "lcr_cropping_win_{name}_offset {lv} != seq_cropping_win_{name}_offset {hv}"
                    ),
                );
            }
        }
    }

    pub(super) fn check_lcr_expected_dims_bounds(
        &mut self,
        xlayer: ExtendedLayerId,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            return;
        }
        let Some((seq_header_id, general)) = self.frame_confirmed_activation_for(xlayer) else {
            return;
        };
        let Some(association) = self.lcr_associations.get(&(xlayer, seq_header_id)) else {
            return;
        };
        let Some(maps) = association.details.maps.as_ref() else {
            return;
        };
        let (lcr_is_global, lcr_id, lcr_offset) =
            (association.lcr_is_global, association.lcr_id, maps.offset);
        let scope = if lcr_is_global { "global" } else { "local" };
        let (hdr_w, hdr_h) = (
            general.max_frame_width.get(),
            general.max_frame_height.get(),
        );
        let expected = maps.max_expected.clone();

        for (mlayer_index, width, height) in expected {
            for (is_width, val, max, dim) in [
                (true, width, hdr_w, "width"),
                (false, height, hdr_h, "height"),
            ] {
                if let Some(v) = val
                    && v > max
                    && self.emitted_once.insert((
                        "lcr/max-expected-dims-exceed-sequence-max",
                        pack_lcr_key(
                            xlayer,
                            seq_header_id,
                            lcr_is_global,
                            lcr_id,
                            mlayer_index * 2 + u8::from(is_width),
                        ),
                        lcr_offset.get(),
                        u64::from(v),
                        u64::from(max),
                    ))
                {
                    report.err(
                        "lcr/max-expected-dims-exceed-sequence-max",
                        "6.8.9",
                        lcr_offset,
                        format!(
                            "activated {scope} layer configuration record {lcr_id}'s expected \
                             dimension for extended layer {} exceeds the maximum from sequence \
                             header {} activated for that layer: \
                             lcr_max_expected_{dim}[{mlayer_index}] {v} > \
                             max_frame_{dim}_minus_1 + 1 = {max} (§ 6.8.9)",
                            xlayer.get(),
                            seq_header_id.get(),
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
                report.err(id, section, obu.offset, message);
            },
        );
    }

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

            let seq_tag = pack_seq_tag(entry.xlayer_id, seq_header_id);
            let ops_key = u64::from(entry.payload_index);
            if let Some((curr, reference)) =
                mlayer_closure_violation(entry.info.mlayer_map, general.mlayer_dependency_map)
                && self
                    .emitted_once
                    .insert(("dep_ops_m", ops_key, ops_offset.get(), 0, seq_tag))
            {
                report.err(
                    "ops/mlayer-dependency-missing",
                    "6.10.7",
                    ops_offset,
                    format!(
                        "OPS {ops_id} operating point {} for extended layer {} includes \
                         embedded layer {curr} but not embedded layer {reference}, which \
                         the activated sequence header {}'s \
                         MLayerDependencyMap[{curr}][{reference}] requires",
                        entry.payload_index,
                        entry.xlayer_id.get(),
                        seq_header_id.get(),
                    ),
                );
            }

            for &(mlayer, tlayer_mask) in &entry.info.tlayer_maps {
                if let Some((curr, reference)) =
                    tlayer_closure_violation(mlayer, tlayer_mask, &general.tlayer_dependency_map)
                    && self.emitted_once.insert((
                        "dep_ops_t",
                        ops_key,
                        ops_offset.get(),
                        u64::from(mlayer),
                        seq_tag,
                    ))
                {
                    report.err(
                        "ops/tlayer-dependency-missing",
                        "6.10.7",
                        ops_offset,
                        format!(
                            "OPS {ops_id} operating point {} for extended layer {} includes \
                             temporal layer {curr} of embedded layer {mlayer} but not \
                             temporal layer {reference}, which the activated sequence header \
                             {}'s TLayerDependencyMap[{mlayer}][{curr}][{reference}] requires",
                            entry.payload_index,
                            entry.xlayer_id.get(),
                            seq_header_id.get(),
                        ),
                    );
                }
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
            "within one coded video sequence with no intervening OPS reset; § 6.10.5 requires the \
             sum be kept constant",
        )
    } else {
        (
            crate::diagnostic::Severity::Warning,
            "decoder-model/buffer-delay-sum-changed-across-cvs",
            "across a coded-video-sequence or OPS-reset boundary; the § 6.4.13 / § 6.10.5 \
             \"video sequence\" scope is unspecified, so this finding is advisory under the broad \
             reading",
        )
    };
    Diagnostic::new(
        severity,
        rule_id,
        format!(
            "operating point set {} operating point {} for obu_xlayer_id {} changes its \
             ops_decoder_buffer_delay + ops_encoder_buffer_delay sum from {} to {} {detail}",
            key.ops_id,
            key.op_index,
            key.xlayer.get(),
            previous_sum,
            sum,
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
    pub(super) fn check_ops_buffer_delay_sums(
        &mut self,
        obu: &ObuEnvelope<'_>,
        ops: &OperatingPointSet,
        options: &ValidationOptions,
        report: &mut ValidationReport,
    ) {
        if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            return;
        }

        let effective_reset_gen =
            self.ops.effective_reset_generation(ops.xlayer_id) + u64::from(ops.reset_flag);
        let scope = BufferDelayScope {
            cvs_epoch: self.cvs.cvs_generation_epoch(ops.xlayer_id),
            reset_generation: effective_reset_gen,
            targeted_reset_generation: self
                .ops
                .targeted_reset_generation(ops.xlayer_id, ops.ops_id),
        };
        let cvs_started = self.cvs.cvs_started(ops.xlayer_id);
        let tu_index = self.cvs.tu_index;

        if ops.ops_cnt > 0 && !self.ops_buffer_delay_sums.is_empty() {
            let mut explicit_mask = 0u32;
            for payload in &ops.payloads {
                if payload.decoder_model_info.is_some() && payload.index < 32 {
                    explicit_mask |= 1u32 << payload.index;
                }
            }
            self.ops_buffer_delay_sums.retain(|key, _| {
                key.xlayer != ops.xlayer_id
                    || key.ops_id != ops.ops_id
                    || (key.op_index < 32 && (explicit_mask & (1u32 << key.op_index)) != 0)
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
            let previous = self.ops_buffer_delay_sums.get(&key).copied();

            if let Some(previous) = previous
                && previous.sum != sum
            {
                if previous.scope == scope {
                    let diagnostic =
                        ops_buffer_delay_diag(true, key, previous.sum, sum, obu.offset);
                    if cvs_started {
                        let on_drop =
                            ops_buffer_delay_diag(false, key, previous.sum, sum, obu.offset);
                        self.cvs.defer_or_emit_with_replacement(
                            ops.xlayer_id,
                            previous.tu_index,
                            diagnostic,
                            Some(on_drop),
                            report,
                        );
                    } else if previous.tu_index == tu_index && !ops.xlayer_id.is_global() {
                        self.cvs.defer_pre_cvs(ops.xlayer_id, diagnostic);
                    }
                } else {
                    report.push(ops_buffer_delay_diag(
                        false,
                        key,
                        previous.sum,
                        sum,
                        obu.offset,
                    ));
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
        if matches!(options.external_hls, ExternalHlsMode::Provided(_)) {
            return;
        }
        let Some((seq_header_id, general)) = self.agreement_activation_for(xlayer) else {
            return;
        };
        let x_idx = usize::from(xlayer.get());
        let Some(info) = general.decoder_model_info else {
            self.seq_buffer_delay_sums[x_idx] = None;
            return;
        };
        let sum = u64::from(info.decoder_buffer_delay) + u64::from(info.encoder_buffer_delay);
        let cvs_epoch = self.cvs.cvs_generation_epoch(xlayer);

        if let Some(previous) = self.seq_buffer_delay_sums[x_idx]
            && previous.cvs_epoch != cvs_epoch
            && previous.sum != sum
        {
            report.warn(
                "decoder-model/buffer-delay-sum-changed-across-cvs",
                "6.4.13",
                activating_offset,
                format!(
                    "the activated sequence header for extended layer {} changes its \
                         decoder_buffer_delay + encoder_buffer_delay sum from {} (sequence header \
                         {}) to {} (sequence header {}) across a coded-video-sequence boundary; \
                         the § 6.4.13 \"video sequence\" scope is unspecified, so this finding is \
                         advisory under the broad reading",
                    xlayer.get(),
                    previous.sum,
                    previous.seq_header_id.get(),
                    sum,
                    seq_header_id.get(),
                ),
            );
        }

        self.seq_buffer_delay_sums[x_idx] = Some(SeqBufferDelayBaseline {
            sum,
            cvs_epoch,
            seq_header_id,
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

        if let Some(record) = self.ops.get(xlayer, br_ops_id) {
            let record_ops_cnt = record.ops_cnt;
            let record_offset = record.offset;
            self.note_rap_reference(
                RapHlsKey::OperatingPointSet {
                    xlayer: xlayer.get(),
                    ops_id: br_ops_id,
                },
                xlayer,
                obu.offset,
            );
            if br_ops_cnt != record_ops_cnt {
                let definition = record_offset.map_or_else(
                    || "supplied externally".to_owned(),
                    |offset| format!("defined at byte {offset}"),
                );
                report.err("brt/ops-count-mismatch", "6.11", obu.offset, format!(
                            "OBU_BUFFER_REMOVAL_TIMING references ops_id {} for obu_xlayer_id \
                             {} with br_ops_cnt {}, but the active operating point set ({definition}) has ops_cnt {}",
                            br_ops_id,
                            xlayer.get(),
                            br_ops_cnt,
                            record_ops_cnt
                        ));
            }
        } else {
            let external_ops_declared = match &options.external_hls {
                ExternalHlsMode::Provided(set) => {
                    set.has_operating_point_set(xlayer.get(), br_ops_id)
                }
                ExternalHlsMode::Disabled | ExternalHlsMode::Objects(_) => false,
            };
            if !external_ops_declared {
                report.err(
                    "brt/unavailable-operating-point-set",
                    "7.3.8.5",
                    obu.offset,
                    format!(
                        "OBU_BUFFER_REMOVAL_TIMING references ops_id {} for obu_xlayer_id \
                             {}, but no operating point set with that id is available in-band \
                             or declared as external HLS",
                        br_ops_id,
                        xlayer.get()
                    ),
                );
            }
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
        for (fingerprint, offset) in std::mem::take(&mut self.current_tu) {
            if !is_rap
                && let Some(previous) = self.previous
                && previous != fingerprint
            {
                report.err(
                    "msdo/non-rap-not-identical",
                    "7.3.8.2",
                    offset,
                    "an OBU_MSDO in a temporal unit that is not a random access point \
                         (it contains no CLK / OLK / RAS OBU, § 7.4.1) differs from the previous \
                         OBU_MSDO; § 7.3.8.2 requires a non-random-access-point OBU_MSDO to be \
                         identical to the previous OBU_MSDO"
                        .to_string(),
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
        let key = (
            "msdo_sub",
            u64::from_le_bytes([
                xlayer.get(),
                seq_header_id.get(),
                ceiling.max_profile,
                ceiling.max_level,
                ceiling.max_tier,
                0,
                0,
                0,
            ]),
            epoch,
            value_space,
            0,
        );
        if !self.emitted_once.insert(key) {
            return;
        }

        for (rule_id, val, max, seq_field, msdo_field) in [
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
                report.err(
                    rule_id,
                    "6.6",
                    anchor,
                    format!(
                        "the sequence header activated for sub-stream obu_xlayer_id {} has \
                         {seq_field} {val}, exceeding the MSDO's {msdo_field} {max} for that \
                         sub-stream (§ 6.6)",
                        xlayer.get(),
                    ),
                );
            }
        }
    }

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
        if !self.emitted_once.insert((
            "msdo_doh",
            u64::from(xlayer.get()) | (u64::from(seq_header_id.get()) << 8),
            epoch,
            0,
            0,
        )) {
            return;
        }
        report.err(
            "msdo/doh-constraint-required",
            "6.6",
            msdo_offset,
            format!(
                "the sequence header activated for extended layer {} has \
                     monotonic_output_order_flag == 0 inside a coded multistream video sequence, \
                     but the MSDO's multistream_doh_constraint_flag == 0; § 6.6 requires \
                     multistream_doh_constraint_flag == 1 when any activated sequence header has \
                     monotonic_output_order_flag == 0",
                xlayer.get(),
            ),
        );
    }
}

pub(super) use splot_core::hls_state::cmvs::{CmvsState, MonotonicVerdict};

pub(super) type CmvsTracker = splot_core::hls_state::cmvs::CmvsTracker<Diagnostic>;

impl ValidatorContext {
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
        if !self
            .emitted_once
            .insert(("cmvs_boundary", msdo_offset.get(), 0, 0, 0))
        {
            return;
        }
        report.err("cmvs/boundary-set-mismatch", "7.3.2", global_offset, format!(
                    "§ 7.3.2: a temporal unit begins a new coded video sequence with no OBU_MSDO \
                     but with the activated global layer configuration record {global_id}, so it \
                     ends the coded multistream video sequence under the MSDO-alone boundary rules \
                     yet continues it under the MSDO-plus-global-LCR rules; § 7.3.2 requires the \
                     two boundary sets to be identical in a CMVS containing both an OBU_MSDO and an \
                     activated global LCR",
                ));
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
