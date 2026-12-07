// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Layer-configuration-record (LCR) validation and Annex A Table A.4 checks (§ 6.8).

use crate::headers::layer_config_record::LayerConfigurationRecord;

/// Typed § 6.8.2 / § 6.8.3 LCR structural violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LcrViolation {
    /// Global LCR `lcr_global_config_record_id` not in `1..=7`.
    GlobalIdOutOfRange(u8),
    /// Global LCR `lcr_xlayer_map` is zero or sets bit 31 (`GLOBAL_XLAYER_ID`).
    GlobalXLayerMapInvalid(u32),
    /// Local LCR `lcr_local_id == 0`.
    LocalIdZero,
}

/// Validates basic § 6.8.2 / § 6.8.3 id and xlayer-map bounds on `record`.
pub fn validate_lcr_record(
    record: &LayerConfigurationRecord,
    mut on_violation: impl FnMut(LcrViolation),
) {
    match record {
        LayerConfigurationRecord::Global(info) => {
            if info.global_config_record_id == 0 || info.global_config_record_id > 7 {
                on_violation(LcrViolation::GlobalIdOutOfRange(
                    info.global_config_record_id,
                ));
            }
            if info.xlayer_map == 0 || (info.xlayer_map & (1u32 << 31)) != 0 {
                on_violation(LcrViolation::GlobalXLayerMapInvalid(info.xlayer_map));
            }
        }
        LayerConfigurationRecord::Local(info) => {
            if info.local_id == 0 {
                on_violation(LcrViolation::LocalIdZero);
            }
        }
    }
}

/// Returns `true` when Annex A Table A.4 LCR presence is satisfied for `profile_idc` and `max_mlayer_id`.
#[must_use]
pub const fn annex_a_lcr_satisfied(
    profile_idc: u8,
    max_mlayer_id: u8,
    has_local_lcr: bool,
    has_global_lcr: bool,
) -> bool {
    if max_mlayer_id == 0 {
        return true;
    }
    match profile_idc {
        1 | 3 | 4 => has_local_lcr,
        2 => has_local_lcr || has_global_lcr,
        _ => true,
    }
}
