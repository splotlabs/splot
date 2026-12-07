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

/// Per-substream § 6.6 PTL ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SubStreamCeiling {
    /// `sub_stream_max_profile`.
    pub max_profile: u8,
    /// `sub_stream_max_level`.
    pub max_level: u8,
    /// `sub_stream_max_tier`.
    pub max_tier: u8,
}

/// The six § 7.3.2 condition-2 CMVS key fields of an `OBU_MSDO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsdoKeyFields {
    /// `multistream_profile_idc`.
    pub profile_idc: u8,
    /// `multistream_level_idx`.
    pub level_idx: u8,
    /// `multistream_tier`.
    pub tier: u8,
    /// `num_streams_minus_2`.
    pub num_streams_minus_2: u8,
    /// `multistream_even_allocation_flag`.
    pub even_allocation_flag: bool,
    /// `multistream_large_picture_idc`.
    pub large_picture_idc: Option<u8>,
}

impl MsdoKeyFields {
    /// Projects the six § 7.3.2 condition-2 key fields from `msdo`.
    #[must_use]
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

/// Outcome of observing an MSDO relative to the previous MSDO (§ 7.3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsdoObservation {
    /// First MSDO observed.
    First,
    /// Key fields equal the previous MSDO.
    Unchanged,
    /// Key fields differ from the previous MSDO.
    Changed,
}

/// Tracks the last-seen [`MsdoKeyFields`] across temporal units.
#[derive(Debug, Default, Clone, Copy)]
pub struct MsdoObserver {
    /// Most recently observed MSDO key fields.
    pub last: Option<MsdoKeyFields>,
}

impl MsdoObserver {
    /// Records `msdo` and returns how its key fields relate to the previous MSDO.
    pub fn observe(&mut self, msdo: &MultistreamDecoderOperation) -> MsdoObservation {
        let fields = MsdoKeyFields::from_msdo(msdo);
        let outcome = match self.last {
            None => MsdoObservation::First,
            Some(previous) if previous == fields => MsdoObservation::Unchanged,
            Some(_) => MsdoObservation::Changed,
        };
        self.last = Some(fields);
        outcome
    }
}

/// Computes merged per-extended-layer [`SubStreamCeiling`]s and their bitmask from `msdo`.
#[must_use]
pub fn compute_substream_ceilings(
    msdo: &MultistreamDecoderOperation,
) -> ([Option<SubStreamCeiling>; 32], u32) {
    let mut ceilings: [Option<SubStreamCeiling>; 32] = [None; 32];
    let mut mask = 0u32;
    for sub in msdo.sub_streams() {
        let declared = SubStreamCeiling {
            max_profile: sub.sub_stream_max_profile,
            max_level: sub.sub_stream_max_level,
            max_tier: sub.sub_stream_max_tier,
        };
        let idx = usize::from(sub.sub_xlayer_id);
        if let Some(slot) = ceilings.get_mut(idx) {
            mask |= 1u32 << idx;
            match slot {
                Some(existing) => {
                    existing.max_profile = existing.max_profile.min(declared.max_profile);
                    existing.max_level = existing.max_level.min(declared.max_level);
                    existing.max_tier = existing.max_tier.min(declared.max_tier);
                }
                None => *slot = Some(declared),
            }
        }
    }
    (ceilings, mask)
}

/// Active validated MSDO state with precomputed per-xlayer ceilings.
#[derive(Debug, Clone)]
pub struct ActiveMsdo {
    /// Parsed MSDO header.
    pub msdo: MultistreamDecoderOperation,
    /// Raw OBU payload bytes for non-RAP identity comparison (§ 7.3.8.2).
    pub payload: Vec<u8>,
    /// § 7.3.2 condition-2 key fields.
    pub key_fields: MsdoKeyFields,
    /// Per-xlayer merged PTL ceilings.
    pub ceilings: [Option<SubStreamCeiling>; 32],
    /// Bitmask of xlayers with a declared ceiling.
    pub ceiling_mask: u32,
}

impl ActiveMsdo {
    /// Builds an [`ActiveMsdo`] from a validated MSDO and its raw payload.
    #[must_use]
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
    #[must_use]
    pub fn ceiling(&self, xlayer_id: u8) -> Option<SubStreamCeiling> {
        self.ceilings.get(usize::from(xlayer_id)).copied().flatten()
    }

    /// Returns `true` when `xlayer_id` appears in this MSDO.
    #[must_use]
    pub fn contains_xlayer(&self, xlayer_id: u8) -> bool {
        self.ceiling(xlayer_id).is_some()
    }
}

/// Typed § 6.6 / Annex A field violation on a parsed `OBU_MSDO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsdoViolation {
    /// `num_streams_minus_2 > 2`.
    NumStreamsOutOfRange(u8),
    /// Reserved `multistream_profile_idc`.
    ReservedProfile(u8),
    /// Reserved `multistream_level_idx` (`22..=30`).
    ReservedLevel(u8),
    /// `multistream_large_picture_idc >= num_streams()` under uneven allocation.
    LargePictureOutOfRange,
    /// `sub_xlayer_id >= GLOBAL_XLAYER_ID`.
    SubXLayerReserved(u8),
    /// `sub_stream_max_profile` is reserved or exceeds `multistream_profile_idc`.
    SubProfileInvalid {
        /// Declared sub-stream profile.
        profile: u8,
        /// Aggregate `multistream_profile_idc`.
        max_profile: u8,
    },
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
            .is_none_or(|idx| u32::from(idx) >= msdo.num_streams())
    {
        on_violation(MsdoViolation::LargePictureOutOfRange);
    }
    for sub in msdo.sub_streams() {
        if sub.sub_xlayer_id >= GLOBAL_XLAYER_ID.get() {
            on_violation(MsdoViolation::SubXLayerReserved(sub.sub_xlayer_id));
        }
        let sub_profile = ProfileIdc::from_bits(sub.sub_stream_max_profile);
        if sub_profile.is_reserved()
            || sub.sub_stream_max_profile > msdo.multistream_profile_idc.get()
        {
            on_violation(MsdoViolation::SubProfileInvalid {
                profile: sub.sub_stream_max_profile,
                max_profile: msdo.multistream_profile_idc.get(),
            });
        }
    }
}

/// Which § 6.8.2 sub-stream PTL field disagreed between MSDO and global LCR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubStreamPtlField {
    /// `sub_stream_max_profile` vs `lcr_seq_profile_idc`.
    Profile,
    /// `sub_stream_max_level` vs `lcr_max_level_idx`.
    Level,
    /// `sub_stream_max_tier` vs `lcr_tier_flag`.
    Tier,
}

/// Typed § 6.8.2 MSDO <-> global LCR agreement violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsdoLcrViolation {
    /// `num_streams() != lcr.xlayer_map.count_ones()`.
    StreamCountMismatch {
        /// Stream count declared by MSDO.
        msdo_count: u32,
        /// Extended layer count declared by global LCR.
        lcr_count: u32,
    },
    /// `sub_xlayer_id` is absent from `lcr.xlayer_map`.
    SubXLayerNotInLcr {
        /// Offending `sub_xlayer_id`.
        sub_xlayer_id: u8,
    },
    /// `multistream_doh_constraint_flag != lcr.doh_constraint_flag`.
    DohFlagMismatch {
        /// MSDO DOH flag.
        msdo: bool,
        /// Global LCR DOH flag.
        lcr: bool,
    },
    /// `multistream_profile_idc` disallowed under defined `lcr_config_idc`.
    AggregateConfigProfileMismatch {
        /// MSDO profile.
        profile_idc: u8,
        /// Global LCR `lcr_config_idc`.
        config_idc: u8,
    },
    /// `interoperability_point(multistream_profile_idc) != lcr_max_interop`.
    AggregateInteropMismatch {
        /// MSDO profile IOP value.
        iop: u8,
        /// Global LCR `lcr_max_interop`.
        max_interop: u8,
    },
    /// `multistream_level_idx != lcr_aggregate_level_idx`.
    AggregateLevelMismatch {
        /// MSDO level index.
        msdo: u8,
        /// Global LCR aggregate level index.
        lcr: u8,
    },
    /// `multistream_tier != lcr_max_tier_flag`.
    AggregateTierMismatch {
        /// MSDO tier.
        msdo: u8,
        /// Global LCR tier flag.
        lcr: bool,
    },
    /// Global LCR `seq_ptl_infos` lacks an entry for `sub_xlayer_id`.
    SubStreamPtlMissing {
        /// Missing extended layer id.
        sub_xlayer_id: u8,
    },
    /// Sub-stream PTL field disagrees with global LCR.
    SubStreamPtlMismatch {
        /// Index of the offending entry in `msdo.sub_streams()`.
        sub_index: usize,
        /// Extended layer id.
        sub_xlayer_id: u8,
        /// Disagreeing PTL field.
        field: SubStreamPtlField,
        /// MSDO value.
        msdo: u8,
        /// Global LCR value.
        lcr: u8,
    },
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
                .find(|entry| entry.xlayer_id == sub.sub_xlayer_id)
            else {
                on_violation(MsdoLcrViolation::SubStreamPtlMissing {
                    sub_xlayer_id: sub.sub_xlayer_id,
                });
                continue;
            };
            if sub.sub_stream_max_profile != ptl.seq_profile_idc.get() {
                on_violation(MsdoLcrViolation::SubStreamPtlMismatch {
                    sub_index,
                    sub_xlayer_id: sub.sub_xlayer_id,
                    field: SubStreamPtlField::Profile,
                    msdo: sub.sub_stream_max_profile,
                    lcr: ptl.seq_profile_idc.get(),
                });
            }
            if sub.sub_stream_max_level != ptl.max_level_idx {
                on_violation(MsdoLcrViolation::SubStreamPtlMismatch {
                    sub_index,
                    sub_xlayer_id: sub.sub_xlayer_id,
                    field: SubStreamPtlField::Level,
                    msdo: sub.sub_stream_max_level,
                    lcr: ptl.max_level_idx,
                });
            }
            if (sub.sub_stream_max_tier != 0) != ptl.tier_flag {
                on_violation(MsdoLcrViolation::SubStreamPtlMismatch {
                    sub_index,
                    sub_xlayer_id: sub.sub_xlayer_id,
                    field: SubStreamPtlField::Tier,
                    msdo: sub.sub_stream_max_tier,
                    lcr: u8::from(ptl.tier_flag),
                });
            }
        }
    }
}
