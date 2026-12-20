// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) fn frame_hash_payload(reserved: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; zeros(7), bit(reserved), zeros(128), align() }
    metadata_short_payload(0x00, 5, &b.into_bytes())
}
pub(crate) fn group_unit_payload(layer_idc: u8, pers_idc: u8) -> Vec<u8> {
    assert_ne!(layer_idc, 3);
    vec![
        0,
        0,
        0,
        6,
        0,
        (layer_idc << 5) | ((pers_idc & 7) << 2),
        0,
        0x80,
    ]
}
pub(crate) fn metadata_short_obu_at(x: u8, first: u8, ty: u8, unit: &[u8]) -> Vec<u8> {
    annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, x),
        &metadata_short_payload(first, ty, unit),
    )
}
pub(crate) fn hdr_mdcv_unit(lmin: u32) -> Vec<u8> {
    let mut u = Vec::new();
    for v in [10u16, 20, 30, 40, 50, 60, 70, 80] {
        u.extend_from_slice(&v.to_be_bytes());
    }
    u.extend_from_slice(&1_000_000u32.to_be_bytes());
    u.extend_from_slice(&lmin.to_be_bytes());
    u
}
pub(crate) fn global_group_cll_obu(xmap: u32, content: [u8; 4]) -> Vec<u8> {
    let n = xmap.count_ones() as u8;
    let mut p = vec![0x00, 0x00, 0x01, (7 + n) << 1, 0x04, 0x64, 0x00];
    p.extend_from_slice(&xmap.to_be_bytes());
    p.extend(std::iter::repeat_n(0b10u8, usize::from(n)));
    p.extend_from_slice(&content);
    p.push(0x80);
    annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), &p)
}

#[test]
fn metadata_semantics_cases_1() {
    chk!(warn "metadata/decoded-frame-hash-reserved-nonzero"; global_metadata_short_stream(&frame_hash_payload(1)));
    chk!(nowarn "metadata/decoded-frame-hash-reserved-nonzero"; global_metadata_short_stream(&frame_hash_payload(0)));
    chk!(err "metadata/scan-type-pic-struct-reserved"; global_metadata_short_stream(&metadata_short_payload(0x00, 8, &[0x68])));
    let r = validate(&global_metadata_short_stream(&[0x08, 0x04, 0x80]));
    assert!(
        !r.errors().any(|d| d.rule_id.starts_with("metadata/")),
        "{r}"
    );
}

#[test]
fn metadata_semantics_batch_1() {
    let (pers, grp, u) = (
        "metadata/persistence-idc-reserved",
        "metadata/group-layer-idc-reserved",
        &[0x12u8, 0x34, 0x56, 0x78],
    );
    macro_rules! meta_warns {
        ($($data:expr => $rule:expr, $want:expr;)*) => {
            $({
                let r = validate(&$data);
                assert_eq!(has_warning(&r, $rule), $want, "{}: {r}", $rule);
                if $want { assert!(only_lacks_coded_layer(&r), "{r}"); }
            })*
        };
    }
    meta_warns! {
        global_metadata_short_stream(&metadata_short_payload(0x04, 1, u)) => pers, true;
        global_metadata_group_stream(&group_unit_payload(0, 4)) => pers, true;
        global_metadata_short_stream(&metadata_short_payload(0x01, 1, u)) => pers, false;
        global_metadata_group_stream(&group_unit_payload(0, 1)) => pers, false;
        global_metadata_short_stream(&[0x0C, 0x01, 0x80]) => pers, false;
        global_metadata_group_stream(&group_unit_payload(4, 1)) => grp, true;
        global_metadata_group_stream(&group_unit_payload(2, 1)) => grp, false;
    }
}

#[test]
fn cancel_unknown_type_emits_nothing() {
    let r = validate(&global_metadata_short_stream(&[0x08, 0x05, 0x80]));
    assert!(
        only_lacks_coded_layer(&r)
            && r.warnings().count() == 0
            && !r
                .diagnostics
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
        ctx.observe_obu(obu, &opts, &mut obs_r);
    }
    assert!(obs_r.diagnostics.is_empty(), "{obs_r}");
}

#[test]
fn metadata_semantics_cases_2() {
    let (u1, u2) = ([0x12, 0x34, 0x56, 0x78], [0x99, 0x99, 0x56, 0x78]);
    let s = annex_b_obu(0x04, &sequence_header_payload(0, 0));
    let cll = "metadata/hdr-cll-repeat-content-differs";
    let g = |f, ty, u: &[u8]| metadata_short_obu_at(31, f, ty, u);
    chk!(cnt cll, 1; td(), g(0x11, 1, &u1), g(0x11, 1, &u2), g(0x01, 1, &[0x00, 0x01, 0x56, 0x78]));
    chk_cases! {
        "metadata/hdr-mdcv-repeat-content-differs" => [td(), g(0x11, 2, &hdr_mdcv_unit(5)), g(0x11, 2, &hdr_mdcv_unit(9))] => true;
        cll =>
            [td(), g(0x11, 1, &u1), g(0x11, 1, &u1)] => false,
            [td(), &s, metadata_short_obu_at(0, 0x11, 1, &u1), td(), annex_b_obu(0x10, &[]), metadata_short_obu_at(0, 0x11, 1, &u2)] => false,
            [td(), g(0x11, 1, &u1), &s, metadata_short_obu_at(0, 0x21, 1, &u2)] => true,
            [td(), g(0x11, 1, &u1), &s, metadata_short_obu_at(0, 0x21, 1, &u1)] => false,
            [td(), g(0x01, 1, &u1), g(0x01, 1, &u2)] => false,
            [td(), g(0x11, 1, &u1), &s, td(), metadata_short_obu_at(0, 0x21, 1, &u2), annex_b_obu(0x10, &[])] => false;
    }
}

#[test]
fn metadata_semantics_batch_3() {
    let (u1, u2) = ([0x12, 0x34, 0x56, 0x78], [0x99, 0x99, 0x56, 0x78]);
    let cll = "metadata/hdr-cll-repeat-content-differs";
    chk_cases! {
        cll =>
            [td(), global_group_cll_obu(0b01, u1), global_group_cll_obu(0b10, u2)] => false,
            [td(), global_group_cll_obu(0b0011, u1), global_group_cll_obu(0b1100, u2)] => false,
            [td(), annex_b_obu(0x04, &sequence_header_payload(0, 0)), metadata_short_obu_at(0, 0x11, 1, &u1), td(), metadata_short_obu_at(0, 0x11, 1, &u2)] => true;
    }
    let r = validate(&obus![
        td(),
        global_group_cll_obu(0b01, u1),
        global_group_cll_obu(0b11, u2)
    ]);
    assert_err_msg(&r, cll, "obu_xlayer_id 0 / obu_mlayer_id 1");
    assert_err_count(&r, cll, 1);
}

#[test]
fn hdr_repeat_finding_locates_the_declaration_inherited_by_the_next_layer() {
    use splot_core::types::{EmbeddedLayerId as M, ExtendedLayerId as X, TemporalLayerId as T};
    use splot_parser::{HdrStatus, Parser};
    let source = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-mlayer2-reproducible-10bit.obu"
    );
    let (headers, pictures) = source.split_at(33);
    let cll = |level| metadata_short_obu_at(0, 0x21, 1, &[3, level, 1, 144]);
    let data = obus![headers, [3, 0x60, 0x60, 0x44], cll(232), cll(132), pictures];
    let mut parser = Parser::with_hdr_metadata();
    for obu in parser.obus(&data, splot_core::span::ByteOffset::new(0)) {
        assert!(obu.is_ok());
    }
    parser.end_temporal_unit();
    let hdr = parser.hdr_metadata(X::BASE, M::from_bits(1), T::BASE);
    let HdrStatus::Effective(light) = hdr.content_light else {
        panic!("{hdr:?}")
    };
    assert_eq!(
        (
            light.value.max_cll,
            light.inherited_from,
            light.origin.offset.get()
        ),
        (900, Some(M::BASE), 48)
    );
    let report = validate(&data);
    let [error] = report.diagnostics.as_slice() else {
        panic!("{report}")
    };
    assert_eq!(error.rule_id, "metadata/hdr-cll-repeat-content-differs");
    assert_eq!(error.byte_offset, Some(light.origin.offset));
}
