// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

#[test]
fn one_sided_spec_ors_smoothness_without_ibp() {
    let spec = one_sided_edge_spec(false, true, 45, UnitEdgeRole::Primary { apply_ibp: false });
    assert!(spec.above);
    assert!(spec.filter_type, "zone-1 without IBP ORs above|left");
    assert_eq!(spec.angle_delta, -45);
    assert!(spec.need_far);
    assert!(!spec.corner_applies, "one-sided zone-1 lacks needLeft");
}

#[test]
fn one_sided_spec_keeps_per_edge_smoothness_under_ibp() {
    let spec = one_sided_edge_spec(false, true, 45, UnitEdgeRole::Primary { apply_ibp: true });
    assert!(!spec.filter_type, "applyIbp keeps the per-edge above type");
    assert!(spec.corner_applies, "applyIbp forces needAbove && needLeft");
    let secondary = one_sided_edge_spec(false, true, 45, UnitEdgeRole::IbpSecondary);
    assert!(!secondary.above);
    assert!(secondary.filter_type, "secondary reads the left type");
    assert_eq!(secondary.angle_delta, 45 - 180 + 180);
    assert!(secondary.need_far, "zone-1 secondary needs the bottom span");
}

#[test]
fn zone3_secondary_reads_above_with_wrapped_angle() {
    let secondary = one_sided_edge_spec(true, false, 203, UnitEdgeRole::IbpSecondary);
    assert!(secondary.above);
    assert!(secondary.filter_type);
    assert_eq!(secondary.angle_delta, 203 - 90 - 180);
    assert!(secondary.need_far, "pAngle > 180 needs the right span");
}
