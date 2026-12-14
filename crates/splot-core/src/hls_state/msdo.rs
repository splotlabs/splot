// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multistream decoder operation (MSDO) state, ceilings, and § 6.8.2 LCR agreement.

use crate::headers::layer_config_record::LcrGlobalInfo;
use crate::headers::sequence::ProfileIdc;
use crate::hls::MultistreamDecoderOperation;
use crate::level::{
    config_idc_allows_profile, interoperability_point, is_defined_config_idc, is_reserved_level,
};
use crate::types::GLOBAL_XLAYER_ID;
pub_structs! {
    /// Per-substream § 6.6 PTL ceiling.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub struct SubStreamCeiling { pub max_profile: u8, pub max_level: u8, pub max_tier: u8 }
    /// The six § 7.3.2 condition-2 CMVS key fields of an `OBU_MSDO`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MsdoKeyFields {
        pub profile_idc: u8, pub level_idx: u8, pub tier: u8,
        pub num_streams_minus_2: u8, pub even_allocation_flag: bool, pub large_picture_idc: Option<u8>,
    }
    /// Tracks the last-seen [`MsdoKeyFields`] across temporal units.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct MsdoObserver { pub last: Option<MsdoKeyFields> }
    /// Active validated MSDO state with precomputed per-xlayer ceilings.
    #[derive(Debug, Clone)]
    pub struct ActiveMsdo {
        pub msdo: MultistreamDecoderOperation, pub payload: Vec<u8>, pub key_fields: MsdoKeyFields,
        pub ceilings: [Option<SubStreamCeiling>; 32], pub ceiling_mask: u32,
    }
}
pub_enums! {
    /// Outcome of observing an MSDO relative to the previous MSDO (§ 7.3.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MsdoObservation { First, Unchanged, Changed }
    /// Typed § 6.6 / Annex A field violation on a parsed `OBU_MSDO`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MsdoViolation {
        NumStreamsOutOfRange(u8), ReservedProfile(u8), ReservedLevel(u8),
        LargePictureOutOfRange, SubXLayerReserved(u8),
        SubProfileInvalid { profile: u8, max_profile: u8 },
    }
    /// Which § 6.8.2 sub-stream PTL field disagreed between MSDO and global LCR.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SubStreamPtlField { Profile, Level, Tier }
    /// Typed § 6.8.2 MSDO <-> global LCR agreement violation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MsdoLcrViolation {
        StreamCountMismatch { msdo_count: u32, lcr_count: u32 },
        SubXLayerNotInLcr { sub_xlayer_id: u8 },
        DohFlagMismatch { msdo: bool, lcr: bool },
        AggregateConfigProfileMismatch { profile_idc: u8, config_idc: u8 },
        AggregateInteropMismatch { iop: u8, max_interop: u8 },
        AggregateLevelMismatch { msdo: u8, lcr: u8 },
        AggregateTierMismatch { msdo: u8, lcr: bool },
        SubStreamPtlMissing { sub_xlayer_id: u8 },
        SubStreamPtlMismatch { sub_index: usize, sub_xlayer_id: u8, field: SubStreamPtlField, msdo: u8, lcr: u8 },
    }
}
impl MsdoKeyFields {
    /// Projects the six § 7.3.2 condition-2 key fields from `msdo`.
    pub const fn from_msdo(msdo: &MultistreamDecoderOperation) -> Self {
        Self {
            profile_idc: msdo.multistream_profile_idc.get(),
            level_idx: msdo.multistream_level_idx,
            tier: msdo.multistream_tier,
            num_streams_minus_2: msdo.num_streams_minus_2,
            even_allocation_flag: msdo.multistream_even_allocation_flag,
            large_picture_idc: msdo.multistream_large_picture_idc,
        }
    }
}
impl MsdoObserver {
    /// Records `msdo` and returns how its key fields relate to the previous MSDO.
    pub fn observe(&mut self, msdo: &MultistreamDecoderOperation) -> MsdoObservation {
        let fields = MsdoKeyFields::from_msdo(msdo);
        let outcome = match self.last {
            None => MsdoObservation::First,
            Some(prev) if prev == fields => MsdoObservation::Unchanged,
            Some(_) => MsdoObservation::Changed,
        };
        self.last = Some(fields);
        outcome
    }
}
/// Computes merged per-extended-layer [`SubStreamCeiling`]s and their bitmask from `msdo`.
pub fn compute_substream_ceilings(
    msdo: &MultistreamDecoderOperation,
) -> ([Option<SubStreamCeiling>; 32], u32) {
    let (mut ceilings, mut mask): ([Option<SubStreamCeiling>; 32], u32) = ([None; 32], 0);
    for sub in msdo.sub_streams() {
        let d = SubStreamCeiling {
            max_profile: sub.sub_stream_max_profile,
            max_level: sub.sub_stream_max_level,
            max_tier: sub.sub_stream_max_tier,
        };
        let idx = usize::from(sub.sub_xlayer_id);
        if let Some(slot) = ceilings.get_mut(idx) {
            mask |= 1u32 << idx;
            match slot {
                Some(e) => {
                    e.max_profile = e.max_profile.min(d.max_profile);
                    e.max_level = e.max_level.min(d.max_level);
                    e.max_tier = e.max_tier.min(d.max_tier);
                }
                None => *slot = Some(d),
            }
        }
    }
    (ceilings, mask)
}
impl ActiveMsdo {
    /// Builds an [`ActiveMsdo`] from a validated MSDO and its raw payload.
    pub fn from_validated(msdo: MultistreamDecoderOperation, payload: &[u8]) -> Self {
        let (ceilings, ceiling_mask) = compute_substream_ceilings(&msdo);
        Self {
            msdo,
            payload: payload.to_vec(),
            key_fields: MsdoKeyFields::from_msdo(&msdo),
            ceilings,
            ceiling_mask,
        }
    }
    /// Returns the ceiling for `xlayer_id`, if declared.
    pub fn ceiling(&self, xlayer_id: u8) -> Option<SubStreamCeiling> {
        self.ceilings.get(usize::from(xlayer_id)).copied().flatten()
    }
    /// Returns `true` when `xlayer_id` appears in this MSDO.
    pub fn contains_xlayer(&self, xlayer_id: u8) -> bool {
        self.ceiling(xlayer_id).is_some()
    }
}
/// Validates § 6.6 / Annex A field constraints on `msdo`.
pub fn validate_msdo_fields(
    msdo: &MultistreamDecoderOperation,
    mut on_violation: impl FnMut(MsdoViolation),
) {
    if msdo.num_streams_minus_2 > 2 {
        on_violation(MsdoViolation::NumStreamsOutOfRange(
            msdo.num_streams_minus_2,
        ));
    }
    if msdo.multistream_profile_idc.is_reserved() {
        on_violation(MsdoViolation::ReservedProfile(
            msdo.multistream_profile_idc.get(),
        ));
    }
    if is_reserved_level(msdo.multistream_level_idx) {
        on_violation(MsdoViolation::ReservedLevel(msdo.multistream_level_idx));
    }
    if !msdo.multistream_even_allocation_flag
        && msdo
            .multistream_large_picture_idc
            .is_none_or(|i| u32::from(i) >= msdo.num_streams())
    {
        on_violation(MsdoViolation::LargePictureOutOfRange);
    }
    for sub in msdo.sub_streams() {
        if sub.sub_xlayer_id >= GLOBAL_XLAYER_ID.get() {
            on_violation(MsdoViolation::SubXLayerReserved(sub.sub_xlayer_id));
        }
        if ProfileIdc::from_bits(sub.sub_stream_max_profile).is_reserved()
            || sub.sub_stream_max_profile > msdo.multistream_profile_idc.get()
        {
            on_violation(MsdoViolation::SubProfileInvalid {
                profile: sub.sub_stream_max_profile,
                max_profile: msdo.multistream_profile_idc.get(),
            });
        }
    }
}
/// Checks § 6.8.2 agreement between `msdo` and global LCR `lcr`.
pub fn check_msdo_global_lcr_agreement(
    msdo: &MultistreamDecoderOperation,
    lcr: &LcrGlobalInfo,
    mut on_violation: impl FnMut(MsdoLcrViolation),
) {
    let xlayer_map = lcr.xlayer_map & 0x7FFF_FFFF;
    let lcr_count = xlayer_map.count_ones();
    if msdo.num_streams() != lcr_count {
        on_violation(MsdoLcrViolation::StreamCountMismatch {
            msdo_count: msdo.num_streams(),
            lcr_count,
        });
    }
    for sub in msdo.sub_streams() {
        if sub.sub_xlayer_id >= 31 || (xlayer_map & (1u32 << u32::from(sub.sub_xlayer_id))) == 0 {
            on_violation(MsdoLcrViolation::SubXLayerNotInLcr {
                sub_xlayer_id: sub.sub_xlayer_id,
            });
        }
    }
    if msdo.multistream_doh_constraint_flag != lcr.doh_constraint_flag {
        on_violation(MsdoLcrViolation::DohFlagMismatch {
            msdo: msdo.multistream_doh_constraint_flag,
            lcr: lcr.doh_constraint_flag,
        });
    }
    if let Some(agg) = lcr.aggregate_info {
        let profile = msdo.multistream_profile_idc.get();
        if is_defined_config_idc(agg.config_idc)
            && !config_idc_allows_profile(agg.config_idc, profile)
        {
            on_violation(MsdoLcrViolation::AggregateConfigProfileMismatch {
                profile_idc: profile,
                config_idc: agg.config_idc,
            });
        }
        if let Some(iop) = interoperability_point(profile)
            && iop.value() != agg.max_interop
        {
            on_violation(MsdoLcrViolation::AggregateInteropMismatch {
                iop: iop.value(),
                max_interop: agg.max_interop,
            });
        }
        if msdo.multistream_level_idx != agg.aggregate_level_idx {
            on_violation(MsdoLcrViolation::AggregateLevelMismatch {
                msdo: msdo.multistream_level_idx,
                lcr: agg.aggregate_level_idx,
            });
        }
        if (msdo.multistream_tier != 0) != agg.max_tier_flag {
            on_violation(MsdoLcrViolation::AggregateTierMismatch {
                msdo: msdo.multistream_tier,
                lcr: agg.max_tier_flag,
            });
        }
    }
    if lcr.seq_ptl_info_present {
        for (sub_index, sub) in msdo.sub_streams().iter().enumerate() {
            let Some(ptl) = lcr
                .seq_ptl_infos
                .iter()
                .find(|e| e.xlayer_id == sub.sub_xlayer_id)
            else {
                on_violation(MsdoLcrViolation::SubStreamPtlMissing {
                    sub_xlayer_id: sub.sub_xlayer_id,
                });
                continue;
            };
            let mut check = |mismatch: bool, field, msdo_v, lcr_v| {
                if mismatch {
                    on_violation(MsdoLcrViolation::SubStreamPtlMismatch {
                        sub_index,
                        sub_xlayer_id: sub.sub_xlayer_id,
                        field,
                        msdo: msdo_v,
                        lcr: lcr_v,
                    });
                }
            };
            check(
                sub.sub_stream_max_profile != ptl.seq_profile_idc.get(),
                SubStreamPtlField::Profile,
                sub.sub_stream_max_profile,
                ptl.seq_profile_idc.get(),
            );
            check(
                sub.sub_stream_max_level != ptl.max_level_idx,
                SubStreamPtlField::Level,
                sub.sub_stream_max_level,
                ptl.max_level_idx,
            );
            check(
                (sub.sub_stream_max_tier != 0) != ptl.tier_flag,
                SubStreamPtlField::Tier,
                sub.sub_stream_max_tier,
                u8::from(ptl.tier_flag),
            );
        }
    }
}
