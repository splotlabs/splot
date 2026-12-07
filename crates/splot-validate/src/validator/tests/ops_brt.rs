// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn ops_brt_cases_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_obu(2, false, 0, 1, 0b10, false, 0)
        ];
        assert_err(&validate(&data), "ops/local-reserved-bits-nonzero");
    }
    {
        let data = obus![temporal_delimiter_obu(), global_ops_idc_obu(3)];
        assert_err(&validate(&data), "ops/mlayer-info-idc-reserved");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_obu(2, false, 0, 1, 0, true, 0)
        ];
        assert_err(&validate(&data), "ops/ptl-reserved-bits-nonzero");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_obu(2, false, 0, 1, 0, false, 1)
        ];
        assert_err(&validate(&data), "ops/payload-size-mismatch");
    }
    {
        let data = obus![temporal_delimiter_obu(), global_ops_inherited_obu(0, 0, 5)];
        assert_err(&validate(&data), "ops/inherited-op-index-out-of-range");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_ops_obu(false, 1, 1),
            global_ops_inherited_obu(0, 1, 5)
        ];
        assert_err(&validate(&data), "ops/inherited-op-index-out-of-range");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_ops_obu(false, 1, 3),
            global_ops_inherited_obu(0, 1, 2)
        ];
        assert_err_count(&validate(&data), "ops/inherited-op-index-out-of-range", 0);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_ops_obu(false, 0, 2),
            brt_dependent_obu(31, 0, 2),
            global_ops_obu(true, 0, 0),
            brt_dependent_obu(31, 0, 2)
        ];
        let report = validate(&data);
        assert_err_count(&report, "brt/unavailable-operating-point-set", 1);
        assert_err_count(&report, "brt/ops-count-mismatch", 0);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_ops_obu(false, 0, 2),
            brt_dependent_obu(31, 0, 2),
            global_ops_obu(false, 0, 3),
            brt_dependent_obu(31, 0, 2)
        ];
        let report = validate(&data);
        assert_err_count(&report, "brt/ops-count-mismatch", 1);
        assert_err_count(&report, "brt/unavailable-operating-point-set", 0);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_ops_obu(false, 0, 2),
            brt_dependent_obu(31, 0, 3)
        ];
        assert_err(&validate(&data), "brt/ops-count-mismatch");
    }
    {
        let data = obus![temporal_delimiter_obu(), brt_dependent_obu(31, 5, 1)];
        assert_err(&validate(&data), "brt/unavailable-operating-point-set");
    }
}

#[test]
fn ops_brt_batch_1() {
    {
        use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
        let data = obus![temporal_delimiter_obu(), brt_dependent_obu(31, 5, 1)];
        let options = ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(31, 5),
            ),
        };
        assert_err_count(
            &validate_opts(&data, &options),
            "brt/unavailable-operating-point-set",
            0,
        );
    }
    {
        use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
        let data = obus![temporal_delimiter_obu(), brt_dependent_obu(31, 5, 1)];
        let options = ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new()
                    .with_sequence_header_id(0)
                    .with_operating_point_set(31, 4),
            ),
        };
        assert_err(
            &validate_opts(&data, &options),
            "brt/unavailable-operating-point-set",
        );
    }
}

#[test]
fn ops_brt_cases_2() {
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(18, 0, 0, 31),
            &[0x01],
        ));
        assert_err(&validate(&data), "bitstream/parse-error");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(&layer_obu_header(15, 0, 0, 31), &[0x81],)
        ];
        assert_err(&validate(&data), "bitstream/parse-error");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            brt_extended_layer_obu(31),
            local_ops_obu(2, false, 0, 1, 0, false, 0)
        ];
        assert_err_count(
            &validate(&data),
            "obu-order/global-hls-after-coded-layer",
            0,
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_obu(2, false, 0, 1, 0, false, 0),
            brt_extended_layer_obu(31)
        ];
        assert_err_count(
            &validate(&data),
            "obu-order/global-hls-after-coded-layer",
            0,
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            brt_extended_layer_obu(2),
            global_ops_obu(false, 0, 1)
        ];
        assert_err(&validate(&data), "obu-order/global-hls-after-coded-layer");
    }
}
