// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn ops_brt_cases_1() {
    use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
    let lops = local_ops_obu(2, false, 0, 1, 0, false, 0);
    chk_cases! {
        "ops/local-reserved-bits-nonzero" => [td(), local_ops_obu(2, false, 0, 1, 0b10, false, 0)] => true;
        "ops/mlayer-info-idc-reserved" => [td(), global_ops_idc_obu(3)] => true;
        "ops/ptl-reserved-bits-nonzero" => [td(), local_ops_obu(2, false, 0, 1, 0, true, 0)] => true;
        "ops/payload-size-mismatch" => [td(), local_ops_obu(2, false, 0, 1, 0, false, 1)] => true;
        "ops/inherited-op-index-out-of-range" =>
            [td(), global_ops_inherited_obu(0, 0, 5)] => true,
            [td(), global_ops_inherited_obu(0, 0, 0)] => true,
            [td(), global_ops_two_points_obu(0)] => false,
            [td(), global_ops_two_points_obu(1)] => true,
            [td(), global_ops_obu(false, 1, 1), global_ops_inherited_obu(0, 1, 5)] => true,
            [td(), global_ops_obu(false, 1, 3), global_ops_inherited_obu(0, 1, 2)] => false;
        "brt/ops-count-mismatch" => [td(), global_ops_obu(false, 0, 2), brt_dependent_obu(31, 0, 3)] => true;
        "brt/unavailable-operating-point-set" => [td(), brt_dependent_obu(31, 5, 1)] => true;
        "bitstream/parse-error" =>
            [td(), annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &[0x01])] => true,
            [td(), annex_b_obu_with_header(&layer_obu_header(15, 0, 0, 31), &[0x81])] => true;
        "obu-order/global-hls-after-coded-layer" =>
            [td(), brt_extended_layer_obu(31), &lops] => false,
            [td(), &lops, brt_extended_layer_obu(31)] => false,
            [td(), brt_extended_layer_obu(2), global_ops_obu(false, 0, 1)] => true;
    }
    let b2 = brt_dependent_obu(31, 0, 2);
    let r = validate(&obus![
        td(),
        global_ops_obu(false, 0, 2),
        &b2,
        global_ops_obu(true, 0, 0),
        &b2
    ]);
    assert_err_count(&r, "brt/unavailable-operating-point-set", 1);
    assert_err_count(&r, "brt/ops-count-mismatch", 0);
    let r = validate(&obus![
        td(),
        global_ops_obu(false, 0, 2),
        &b2,
        global_ops_obu(false, 0, 3),
        &b2
    ]);
    assert_err_count(&r, "brt/ops-count-mismatch", 1);
    assert_err_count(&r, "brt/unavailable-operating-point-set", 0);

    let d = obus![td(), brt_dependent_obu(31, 5, 1)];
    let mk = |set| ValidationOptions {
        external_hls: ExternalHlsMode::Provided(set),
    };
    assert_err_count(
        &validate_opts(
            &d,
            &mk(ExternalHlsSet::new().with_operating_point_set(31, 5)),
        ),
        "brt/unavailable-operating-point-set",
        0,
    );
    assert_err(
        &validate_opts(
            &d,
            &mk(ExternalHlsSet::new()
                .with_sequence_header_id(0)
                .with_operating_point_set(31, 4)),
        ),
        "brt/unavailable-operating-point-set",
    );
}
