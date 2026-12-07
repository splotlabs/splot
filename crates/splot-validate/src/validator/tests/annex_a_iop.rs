// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn annex_a_iop_cases_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_ptl(1, 1, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        let report = validate(&data);
        assert_err_sec(&report, "annex-a/msdo-required-for-iop", "A.2");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("annex-a/msdo-")
                    || d.rule_id == "annex-a/lcr-required-for-iop"),
            "a single-xlayer IOP0 CVS needs no MSDO/LCR; report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_ptl(1, 1, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("annex-a/msdo-")),
            "the MSDO satisfies the IOP0 multi-xlayer requirement; report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            seq_header_obu_ptl(0, 1, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_ptl(1, 2, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        assert_no_err(&validate(&data), "annex-a/msdo-required-for-iop");
    }
}

#[test]
fn annex_a_iop_batch_1() {
    {
        let global = global_lcr_obu_agreement(1, 0b1, None, None, false);
        let mut data = temporal_delimiter_obu();
        data.extend(global);
        let payload = seq_header_payload_lcr_ref(0, 2, 0, false, true, 0, 1);
        data.extend(annex_b_obu(0x04, &payload));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
        data.extend(frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0));
        assert_err_sec(&validate(&data), "annex-a/lcr-required-for-iop", "A.2");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b1, None, None, false);
        let mut data = temporal_delimiter_obu();
        data.extend(global);
        let payload = seq_header_payload_lcr_ref(0, 2, 0, false, true, 1, 1);
        data.extend(annex_b_obu(0x04, &payload));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
        data.extend(frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0));
        assert_no_err(&validate(&data), "annex-a/lcr-required-for-iop");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_ptl(1, 1, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        let options = ext_hls_seq(0);
        let report = validate_opts(&data, &options);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("annex-a/") && d.rule_id.ends_with("-for-iop")),
            "external HLS suppresses the Table A.4 presence checks; report was: {report}"
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        let payload = seq_header_payload_lcr_ref(0, 5, 0, false, true, 0, 0);
        data.extend(annex_b_obu(0x04, &payload));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0));
        let payload1 = seq_header_payload_lcr_ref(1, 5, 0, false, true, 0, 0);
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(1, 0, 0, 1),
            &payload1,
        ));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1));
        let report = validate(&data);
        assert!(
            !report.errors().any(|d| d.rule_id.ends_with("-for-iop")),
            "a reserved profile leaves the Table A.4 row undeterminable; report was: {report}"
        );
    }
}

#[test]
fn annex_a_iop_cases_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            seq_header_obu_ptl(1, 1, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_err(&validate(&data), "annex-a/msdo-required-for-iop");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            seq_header_obu_ptl(1, 1, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)
        ];
        assert_err(&validate(&data), "annex-a/msdo-required-for-iop");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_no_err(&validate(&data), "annex-a/msdo-required-for-iop");
    }
    {
        let global_a = global_lcr_obu_agreement(1, 0b1, None, None, false);
        let global_b = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            global_a,
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            global_b,
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "annex-a/msdo-required-for-iop");
    }
}

pub(in crate::validator::tests) const MFH_HEADER: u8 = 3 << 2;
pub(in crate::validator::tests) const BRT_HEADER: u8 = 15 << 2;
pub(in crate::validator::tests) const LEADING_SEF_HEADER: u8 = 11 << 2;
pub(in crate::validator::tests) const REGULAR_SEF_HEADER: u8 = 12 << 2;

#[test]
fn annex_a_iop_batch_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &seq_header_payload_lcr_ref(0, 0, 0, false, true, 0, 1),
            ),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_err_sec(&validate(&data), "annex-a/layer-budget-exceeds-iop", "A.2");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &seq_header_payload_lcr_ref(0, 1, 0, false, true, 0, 1),
            ),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_ptl(1, 1, 1, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        assert_err_sec(&validate(&data), "annex-a/layer-budget-exceeds-iop", "A.2");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_ptl(0, 0, 0, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_no_err(&validate(&data), "annex-a/layer-budget-exceeds-iop");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &seq_header_payload_lcr_ref(0, 2, 0, false, true, 0, 1),
            ),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            seq_header_obu_ptl(1, 1, 2, 0, false, true),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        assert_no_err(&validate(&data), "annex-a/layer-budget-exceeds-iop");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &seq_header_payload_lcr_ref(0, 0, 0, false, true, 0, 1),
            ),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        let options = ext_hls_seq(0);
        assert_no_err(
            &validate_opts(&data, &options),
            "annex-a/layer-budget-exceeds-iop",
        );
    }
}
