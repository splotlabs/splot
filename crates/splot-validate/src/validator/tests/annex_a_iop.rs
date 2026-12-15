// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) const MFH_HEADER: u8 = 3 << 2;
pub(crate) const BRT_HEADER: u8 = 15 << 2;
pub(crate) const LEADING_SEF_HEADER: u8 = 11 << 2;
pub(crate) const REGULAR_SEF_HEADER: u8 = 12 << 2;

#[test]
fn annex_a_iop_cases_1() {
    let (s0, s1) = (
        seq_header_obu_ptl(0, 0, 0, 0, false, true),
        seq_header_obu_ptl(1, 1, 0, 0, false, true),
    );
    let (f0, f1) = (
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1),
    );
    let (msdo, rule) = (
        msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
        "annex-a/msdo-required-for-iop",
    );
    chk!(sec rule, "A.2"; td(), &s0, &f0, &s1, &f1);
    chk!(noerrs &[rule, "annex-a/lcr-required-for-iop"]; td(), &s0, &f0);
    chk_cases! {
        rule =>
            [td(), &msdo, &s0, &f0, &s1, &f1] => false,
            [td(), &s0, &f0, td(), &msdo, seq_header_obu_ptl(0, 1, 0, 0, false, true), &f0, seq_header_obu_ptl(1, 2, 0, 0, false, true), &f1] => false,
            [td(), &s0, &f0, td(), &s1, &f1, &f0] => true,
            [td(), &s0, &f0, td(), &s1, frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)] => true,
            [td(), &msdo, &s0, &f0] => false,
            [td(), global_lcr_obu_agreement(1, 0b1, None, None, false), seq_header_obu_lcr_ref(0, 0, 0, true, 1), &f0, td(), global_lcr_obu_agreement(1, 0b11, None, None, false), &f0, td()] => false;
    }
}

#[test]
fn annex_a_iop_batch_1() {
    let glcr = global_lcr_obu_agreement(1, 0b1, None, None, false);
    let (f0, f_m1) = (
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0),
    );
    chk!(sec "annex-a/lcr-required-for-iop", "A.2"; td(), &glcr, annex_b_obu(0x04, &seq_header_payload_lcr_ref(0, 2, 0, false, true, 0, 1)), &f0, &f_m1);
    chk!(ok "annex-a/lcr-required-for-iop"; td(), &glcr, annex_b_obu(0x04, &seq_header_payload_lcr_ref(0, 2, 0, false, true, 1, 1)), &f0, &f_m1);
    let two = obus![
        td(),
        seq_header_obu_ptl(0, 0, 0, 0, false, true),
        &f0,
        seq_header_obu_ptl(1, 1, 0, 0, false, true),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
    ];
    assert!(
        !validate_opts(&two, &ext_hls_seq(0))
            .errors()
            .any(|d| d.rule_id.starts_with("annex-a/") && d.rule_id.ends_with("-for-iop"))
    );
    let res = obus![
        td(),
        annex_b_obu(
            0x04,
            &seq_header_payload_lcr_ref(0, 5, 0, false, true, 0, 0)
        ),
        &f0,
        sequence_obu(1, &seq_header_payload_lcr_ref(1, 5, 0, false, true, 0, 0)),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
    ];
    assert!(
        !validate(&res)
            .errors()
            .any(|d| d.rule_id.ends_with("-for-iop"))
    );
}

#[test]
fn annex_a_iop_batch_2() {
    let (f0, f1) = (
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1),
    );
    let rule = "annex-a/layer-budget-exceeds-iop";
    let p0_m1 = obus![
        td(),
        annex_b_obu(
            0x04,
            &seq_header_payload_lcr_ref(0, 0, 0, false, true, 0, 1)
        ),
        &f0
    ];
    check_sec(&p0_m1, rule, "A.2");
    assert_no_err(&validate_opts(&p0_m1, &ext_hls_seq(0)), rule);
    chk!(sec rule, "A.2"; td(), annex_b_obu(0x04, &seq_header_payload_lcr_ref(0, 1, 0, false, true, 0, 1)), &f0, seq_header_obu_ptl(1, 1, 1, 0, false, true), &f1);
    chk!(ok rule; td(), seq_header_obu_ptl(0, 0, 0, 0, false, true), &f0);
    chk!(ok rule; td(), annex_b_obu(0x04, &seq_header_payload_lcr_ref(0, 2, 0, false, true, 0, 1)), &f0, seq_header_obu_ptl(1, 1, 2, 0, false, true), &f1);
}
