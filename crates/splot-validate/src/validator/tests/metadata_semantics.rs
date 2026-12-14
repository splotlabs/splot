// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn frame_hash_payload(reserved: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; zeros(7), bit(reserved), zeros(128), align() }
    metadata_short_payload(0x00, 5, &b.into_bytes())
}

pub(in crate::validator::tests) fn group_unit_payload(
    layer_idc: u8,
    persistence_idc: u8,
) -> Vec<u8> {
    assert_ne!(layer_idc, 3);
    vec![
        0x00,
        0x00,
        0x00,
        0x06,
        0x00,
        (layer_idc << 5) | ((persistence_idc & 0x07) << 2),
        0x00,
        0x80,
    ]
}

pub(in crate::validator::tests) fn metadata_short_obu_at(
    xlayer: u8,
    first: u8,
    metadata_type: u8,
    unit: &[u8],
) -> Vec<u8> {
    annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, xlayer),
        &metadata_short_payload(first, metadata_type, unit),
    )
}

pub(in crate::validator::tests) fn hdr_mdcv_unit(luminance_min: u32) -> Vec<u8> {
    let mut u = Vec::new();
    for v in [10u16, 20, 30, 40, 50, 60, 70, 80] {
        u.extend_from_slice(&v.to_be_bytes());
    }
    u.extend_from_slice(&1_000_000u32.to_be_bytes());
    u.extend_from_slice(&luminance_min.to_be_bytes());
    u
}

pub(in crate::validator::tests) fn global_group_cll_obu(
    xlayer_map: u32,
    content: [u8; 4],
) -> Vec<u8> {
    let n = xlayer_map.count_ones() as u8;
    let mut p = vec![0x00, 0x00, 0x01, (7 + n) << 1, 0x04, 0x64, 0x00];
    p.extend_from_slice(&xlayer_map.to_be_bytes());
    p.extend(std::iter::repeat_n(0b10u8, usize::from(n)));
    p.extend_from_slice(&content);
    p.push(0x80);
    annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), &p)
}

#[test]
fn metadata_semantics_cases_1() {
    assert_warn(
        &validate(&global_metadata_short_stream(&frame_hash_payload(1))),
        "metadata/decoded-frame-hash-reserved-nonzero",
    );
    assert!(!has_warning(
        &validate(&global_metadata_short_stream(&frame_hash_payload(0))),
        "metadata/decoded-frame-hash-reserved-nonzero"
    ));
    check_err(
        &global_metadata_short_stream(&metadata_short_payload(0x00, 8, &[0x68])),
        "metadata/scan-type-pic-struct-reserved",
    );
    let r = validate(&global_metadata_short_stream(&[0x08, 0x04, 0x80]));
    assert!(
        !r.errors().any(|d| d.rule_id.starts_with("metadata/")),
        "{r}"
    );
}

#[test]
fn metadata_semantics_batch_1() {
    let pers = "metadata/persistence-idc-reserved";
    let grp = "metadata/group-layer-idc-reserved";
    for (data, rule, want) in [
        (
            global_metadata_short_stream(&metadata_short_payload(
                0x04,
                1,
                &[0x12, 0x34, 0x56, 0x78],
            )),
            pers,
            true,
        ),
        (
            global_metadata_group_stream(&group_unit_payload(0, 4)),
            pers,
            true,
        ),
        (
            global_metadata_short_stream(&metadata_short_payload(
                0x01,
                1,
                &[0x12, 0x34, 0x56, 0x78],
            )),
            pers,
            false,
        ),
        (
            global_metadata_group_stream(&group_unit_payload(0, 1)),
            pers,
            false,
        ),
        (
            global_metadata_short_stream(&[0x0C, 0x01, 0x80]),
            pers,
            false,
        ),
        (
            global_metadata_group_stream(&group_unit_payload(4, 1)),
            grp,
            true,
        ),
        (
            global_metadata_group_stream(&group_unit_payload(2, 1)),
            grp,
            false,
        ),
    ] {
        let r = validate(&data);
        assert_eq!(has_warning(&r, rule), want, "{rule}: {r}");
        if want {
            assert!(only_lacks_coded_layer(&r), "{r}");
        }
    }
}

#[test]
fn cancel_unknown_type_emits_nothing() {
    let r = validate(&global_metadata_short_stream(&[0x08, 0x05, 0x80]));
    assert!(
        only_lacks_coded_layer(&r) && r.warnings().count() == 0,
        "{r}"
    );
    assert!(
        !r.diagnostics
            .iter()
            .any(|d| d.rule_id.starts_with("metadata/")),
        "{r}"
    );
}

#[test]
fn metadata_truncated_observer_is_silent() {
    let data = obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), &[0x00, 0x01]),
        annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), &[0x00])
    ];
    let r = validate(&data);
    assert_err(&r, "metadata/unit-payload-underflow");
    assert_err(&r, "bitstream/parse-error");
    assert_no_errs(
        &r,
        &[
            "metadata/hdr-cll-repeat-content-differs",
            "metadata/hdr-mdcv-repeat-content-differs",
            "metadata/hdr-cll-first-coded-picture",
            "metadata/hdr-mdcv-first-coded-picture",
        ],
    );
    let obus = splot_core::annexb::parse_annex_b_obus(&data).unwrap_or_default();
    assert_eq!(obus.len(), 3);
    let (opts, mut obs_r, mut ctx) = (
        ValidationOptions::default(),
        ValidationReport::new(),
        ValidatorContext::default(),
    );
    for obu in &obus {
        let mut parsed = crate::checks::ParsedObuPayload::parse(obu);
        ctx.observe_obu(obu, &mut parsed, &opts, &mut obs_r);
    }
    assert!(obs_r.diagnostics.is_empty(), "{obs_r}");
}

#[test]
fn metadata_semantics_batch_2() {
    let u1 = [0x12, 0x34, 0x56, 0x78];
    let g11 = |u: &[u8]| {
        annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &metadata_short_payload(0x11, 1, u),
        )
    };
    check_ok(
        &obus![td(), g11(&u1), g11(&u1)],
        "metadata/hdr-cll-repeat-content-differs",
    );
    check_cnt(
        &obus![
            td(),
            g11(&u1),
            g11(&[0x99, 0x99, 0x56, 0x78]),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &metadata_short_payload(0x01, 1, &[0x00, 0x01, 0x56, 0x78])
            )
        ],
        "metadata/hdr-cll-repeat-content-differs",
        1,
    );
}

#[test]
fn metadata_semantics_cases_2() {
    let u1 = [0x12, 0x34, 0x56, 0x78];
    let u2 = [0x99, 0x99, 0x56, 0x78];
    let s = annex_b_obu(0x04, &sequence_header_payload(0, 0));
    let cll = "metadata/hdr-cll-repeat-content-differs";
    let g = |f, ty, u: &[u8]| {
        annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &metadata_short_payload(f, ty, u),
        )
    };
    check_cases(&[
        (
            obus![
                td(),
                g(0x11, 2, &hdr_mdcv_unit(5)),
                g(0x11, 2, &hdr_mdcv_unit(9))
            ],
            "metadata/hdr-mdcv-repeat-content-differs",
            true,
        ),
        (
            obus![
                td(),
                &s,
                metadata_short_obu_at(0, 0x11, 1, &u1),
                td(),
                annex_b_obu(0x10, &[]),
                metadata_short_obu_at(0, 0x11, 1, &u2)
            ],
            cll,
            false,
        ),
        (
            obus![
                td(),
                g(0x11, 1, &u1),
                &s,
                metadata_short_obu_at(0, 0x21, 1, &u2)
            ],
            cll,
            true,
        ),
        (
            obus![
                td(),
                g(0x11, 1, &u1),
                &s,
                metadata_short_obu_at(0, 0x21, 1, &u1)
            ],
            cll,
            false,
        ),
        (obus![td(), g(0x01, 1, &u1), g(0x01, 1, &u2)], cll, false),
        (
            obus![
                td(),
                g(0x11, 1, &u1),
                &s,
                td(),
                metadata_short_obu_at(0, 0x21, 1, &u2),
                annex_b_obu(0x10, &[])
            ],
            cll,
            false,
        ),
    ]);
}

#[test]
fn metadata_semantics_batch_3() {
    let u1 = [0x12, 0x34, 0x56, 0x78];
    let u2 = [0x99, 0x99, 0x56, 0x78];
    let cll = "metadata/hdr-cll-repeat-content-differs";
    check_cases(&[
        (
            obus![
                td(),
                global_group_cll_obu(0b01, u1),
                global_group_cll_obu(0b10, u2)
            ],
            cll,
            false,
        ),
        (
            obus![
                td(),
                global_group_cll_obu(0b0011, u1),
                global_group_cll_obu(0b1100, u2)
            ],
            cll,
            false,
        ),
        (
            obus![
                td(),
                annex_b_obu(0x04, &sequence_header_payload(0, 0)),
                metadata_short_obu_at(0, 0x11, 1, &u1),
                td(),
                metadata_short_obu_at(0, 0x11, 1, &u2)
            ],
            cll,
            true,
        ),
    ]);
    let r = validate(&obus![
        td(),
        global_group_cll_obu(0b01, u1),
        global_group_cll_obu(0b11, u2)
    ]);
    assert_err_msg(&r, cll, "obu_xlayer_id 0 / obu_mlayer_id 1");
    assert_err_count(&r, cll, 1);
}
